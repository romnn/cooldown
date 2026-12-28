//! The shared HTTP client: one `reqwest::Client`, an on-disk cache with ETag/TTL refresh, a
//! per-host concurrency cap with optional per-host request pacing, a per-host backoff from a
//! throttling host within a retry budget, and offline/fresh modes.
//!
//! - `--offline` uses only the cache and returns [`CoreError::OfflineMiss`] on a miss.
//! - `--fresh`/`--no-cache`: no cached copy is read, so every response is downloaded in full (CI
//!   gates use it).
//! - On a transient failure with a cached copy, the stale copy is served (better than failing an
//!   `outdated`); with no cache, the transient error propagates so `check` can fail closed.

use crate::cache::{CacheEntry, read_entry, write_entry};
use cooldown_core::CoreError;
use indoc::formatdoc;
use jiff::Timestamp;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tracing::Instrument as _;

/// The backoff before the first retry of a throttled request that names no `Retry-After`.
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
/// The longest backoff between two retries that names no `Retry-After`.
const MAX_BACKOFF: Duration = Duration::from_mins(1);
/// The wait before the one retry of a request whose connection failed.
const TRANSPORT_RETRY_DELAY: Duration = Duration::from_millis(500);
/// How far apart the requests a host's pause held come back, at most.
const PAUSE_SPREAD: Duration = Duration::from_secs(1);
/// The longest pause a `Retry-After` can ask for; a longer one could not be scheduled.
const MAX_PAUSE: Duration = Duration::from_hours(24);
/// The largest decompressed body a response may have, which only stops a runaway one.
///
/// npm records publish times only in the full document of a package, which lists every version ever
/// published: 75 MiB for the largest known one at the end of 2026, and growing.
const MAX_RESPONSE_BYTES: usize = 512 * 1024 * 1024;

/// Configuration knobs for a [`SharedHttp`] client.
#[derive(Debug, Clone)]
pub struct HttpOptions {
    /// Serve from cache only; a miss is a hard [`CoreError::OfflineMiss`] (the `--offline` mode).
    pub offline: bool,
    /// Read no cached copy, not even to revalidate it (the `--fresh`/`--no-cache` mode).
    /// [`offline`](Self::offline) wins over it.
    pub fresh: bool,
    /// The `User-Agent` header sent on every request.
    pub user_agent: String,
    /// The maximum number of in-flight requests allowed per host.
    pub per_host_concurrency: usize,
    /// Per-host minimum spacing between outgoing requests, keyed by host (e.g. `"api.github.com"`).
    /// A listed host has its requests started at least this far apart, keeping a strict registry
    /// under its rate budget; a host with no entry is bounded only by [`per_host_concurrency`].
    ///
    /// [`per_host_concurrency`]: HttpOptions::per_host_concurrency
    pub per_host_min_interval: HashMap<String, Duration>,
    /// The per-request timeout applied by the underlying `reqwest::Client`.
    pub request_timeout: Duration,
    /// How long a request may keep retrying a host that answers 429 or a 5xx, counted from its
    /// first attempt; [`Duration::ZERO`] retries never.
    pub retry_for: Duration,
}

impl Default for HttpOptions {
    fn default() -> Self {
        HttpOptions {
            offline: false,
            fresh: false,
            user_agent: concat!(
                "cooldown/",
                env!("CARGO_PKG_VERSION"),
                " (+https://github.com/romnn/cooldown)"
            )
            .to_string(),
            per_host_concurrency: 16,
            per_host_min_interval: default_host_min_intervals(),
            request_timeout: Duration::from_secs(30),
            retry_for: Duration::from_mins(2),
        }
    }
}

/// Built-in per-host request spacing. Only registries with a strict rate budget are listed;
/// everything else is governed by the concurrency cap alone. `api.github.com` (Swift package
/// discovery) has a 60-requests/hour unauthenticated budget and trips secondary limits on bursts,
/// so its requests are spaced ~1s apart — polite, and never bursty enough to draw a 403/429.
fn default_host_min_intervals() -> HashMap<String, Duration> {
    HashMap::from([("api.github.com".to_string(), Duration::from_secs(1))])
}

/// A response served by [`SharedHttp::get`], from the network or the on-disk cache.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    /// The HTTP status code (a cached or revalidated copy carries its original status).
    pub status: u16,
    /// The response body as text.
    pub body: String,
    /// `true` if served from cache (a fresh hit, a 304 revalidation, or a stale fallback).
    pub from_cache: bool,
    /// `true` if the server answered this request, with the body or with a `304` for the cached
    /// copy, so the body is what it serves now.
    pub answered: bool,
    /// `true` if the served cached copy was past its TTL — an offline hit on an aged entry, or
    /// the stale fallback after a network failure.
    ///
    /// Data that may only *loosen* a decision while fresh, such as the advisory feed, must not be
    /// used for that from such a copy.
    pub stale: bool,
    /// The instant the response's `Last-Modified` header names, or `None` when the server sent
    /// none or one that is not an HTTP date.
    ///
    /// A cached copy carries the header of the response it was stored from, and a `304`
    /// revalidation updates it when the server sends one.
    pub last_modified: Option<Timestamp>,
}

impl HttpResponse {
    /// Returns `true` if the status is a 2xx success.
    #[must_use]
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
    /// Returns `true` if the status signals "absent" (404 or 410).
    ///
    /// 404/410 are the single "absent" signal in the GOPROXY protocol and crates.io index.
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        self.status == 404 || self.status == 410
    }
}

/// The shared HTTP client, on-disk cache, and per-host concurrency limiter.
///
/// Cheap to [`Clone`] — the state lives behind an [`Arc`], so every clone shares one
/// `reqwest::Client`, one cache directory, and one set of per-host semaphores.
/// Construct it with [`Self::new`] and fetch through [`Self::get`].
#[derive(Clone)]
pub struct SharedHttp {
    inner: Arc<Inner>,
}

struct Inner {
    client: reqwest::Client,
    /// Sends the requests that carry a credential.
    credentialed_client: reqwest::Client,
    cache_dir: PathBuf,
    opts: HttpOptions,
    hosts: Mutex<HashMap<String, Arc<Host>>>,
    // This shared lease excludes pruning for the lifetime of every cloned HTTP client.
    #[expect(
        dead_code,
        reason = "the open file holds a shared cache-maintenance lock until the last client drops"
    )]
    cache_lease: Option<std::fs::File>,
}

/// One registry host as every clone of a [`SharedHttp`] sees it: its concurrency cap and when it
/// may be asked next.
///
/// Requests to a host with a minimum interval start at least that far apart, so a strict registry
/// is never hit in a burst.
/// A host that answers 429 is paused for every request at once, since requests retrying on their
/// own would keep its throttle in force.
struct Host {
    permits: Semaphore,
    interval: Duration,
    turns: Mutex<Turns>,
}

struct Turns {
    /// The earliest instant the next request to a paced host may start.
    next: Instant,
    /// Until when the host asked to be left alone.
    paused_until: Instant,
}

/// Whether a request holding a permit may go to its host now.
enum Turn {
    Go,
    /// Release the permit and ask again at this instant.
    Wait(Instant),
    /// The host is paused past the request's retry budget.
    GiveUp,
}

/// How long one request may keep starting retries, from its first refusal or the first pause it
/// waits for, so time spent queued behind ordinary traffic costs it nothing.
struct Budget {
    retry_for: Duration,
    deadline: Option<Instant>,
}

impl Budget {
    fn new(retry_for: Duration) -> Self {
        Budget {
            retry_for,
            deadline: None,
        }
    }

    /// The instant past which the request starts no retry, fixed the first time it is asked.
    fn deadline(&mut self) -> Instant {
        *self.deadline.get_or_insert_with(|| {
            let now = Instant::now();
            now.checked_add(self.retry_for)
                .unwrap_or_else(|| now + MAX_PAUSE)
        })
    }
}

impl Host {
    fn new(concurrency: usize, interval: Duration) -> Self {
        let now = Instant::now();
        Host {
            permits: Semaphore::new(concurrency.max(1)),
            interval,
            turns: Mutex::new(Turns {
                next: now,
                paused_until: now,
            }),
        }
    }

    /// Decides whether a request that holds a permit may go now, and claims the host's next paced
    /// turn when it may.
    ///
    /// A request held by a pause comes back at its own random instant just after the pause, so the
    /// held requests do not all return at once.
    /// Once a request's budget runs, no wait of any kind starts it past the deadline.
    fn turn(&self, budget: &mut Budget) -> Turn {
        let now = Instant::now();
        let mut turns = self.turns.lock();
        let wait = if turns.paused_until > now {
            // A pause starts the budget of a request it holds.
            budget.deadline();
            turns.paused_until + jitter(PAUSE_SPREAD)
        } else {
            turns.next
        };
        if budget
            .deadline
            .is_some_and(|deadline| wait.max(now) > deadline)
        {
            return Turn::GiveUp;
        }
        if wait > now {
            return Turn::Wait(wait);
        }
        turns.next = now + self.interval;
        Turn::Go
    }

    /// Waits for an in-flight slot and this host's turn, or returns `None` when the host is paused
    /// past the request's `budget`.
    ///
    /// A request waits for its turn without its permit, so neither pacing nor a pause ever
    /// occupies a slot, and it is admitted only while it holds one, so no turn is booked for a
    /// request that cannot send.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Transient`] if the semaphore was closed, which never happens.
    async fn admit(
        &self,
        budget: &mut Budget,
    ) -> Result<Option<tokio::sync::SemaphorePermit<'_>>, CoreError> {
        loop {
            let acquire = self.permits.acquire();
            // Once the budget runs, a request waits for a slot only until its deadline.
            let acquired = match budget.deadline {
                Some(deadline) => {
                    let deadline = tokio::time::Instant::from_std(deadline);
                    match tokio::time::timeout_at(deadline, acquire).await {
                        Ok(acquired) => acquired,
                        Err(_) => return Ok(None),
                    }
                }
                None => acquire.await,
            };
            let permit = acquired.map_err(|error| CoreError::transient(error.to_string()))?;
            match self.turn(budget) {
                Turn::Go => return Ok(Some(permit)),
                Turn::GiveUp => return Ok(None),
                Turn::Wait(until) => {
                    // The wait holds no request slot, so other requests run meanwhile.
                    // ast-grep-ignore: no-explicit-drop
                    drop(permit);
                    tokio::time::sleep_until(tokio::time::Instant::from_std(until)).await;
                }
            }
        }
    }

    fn pause_until(&self, until: Instant) {
        let mut turns = self.turns.lock();
        turns.paused_until = turns.paused_until.max(until);
    }
}

/// Follows redirects on the server a request's credential is for, and one to another server, which
/// does not get the credential, but none from there.
fn redirects_with_a_credential() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let origin = |url: Option<&reqwest::Url>| url.map(reqwest::Url::origin);
        let requested = attempt.previous();
        if origin(requested.last()) == origin(requested.first()) {
            reqwest::redirect::Policy::default().redirect(attempt)
        } else {
            attempt.stop()
        }
    })
}

impl SharedHttp {
    /// Builds a client rooted at `cache_dir` with the given [`HttpOptions`].
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::System`] if the underlying `reqwest::Client` cannot be built (for
    /// example, the platform TLS backend fails to initialize).
    pub fn new(cache_dir: impl Into<PathBuf>, opts: HttpOptions) -> Result<Self, CoreError> {
        let cache_dir = cache_dir.into();
        let client = |redirects| {
            reqwest::Client::builder()
                .user_agent(&opts.user_agent)
                .gzip(true)
                .timeout(opts.request_timeout)
                .redirect(redirects)
                .build()
                .map_err(|e| CoreError::System(format!("build http client: {e}")))
        };
        let credentialed_client = client(redirects_with_a_credential())?;
        let client = client(reqwest::redirect::Policy::default())?;
        let cache_lease = crate::cache::protect_from_prune(&cache_dir);
        Ok(SharedHttp {
            inner: Arc::new(Inner {
                client,
                credentialed_client,
                cache_dir,
                opts,
                hosts: Mutex::new(HashMap::new()),
                cache_lease,
            }),
        })
    }

    /// Returns the [`HttpOptions`] this client was built with.
    #[must_use]
    pub fn options(&self) -> &HttpOptions {
        &self.inner.opts
    }

    /// Returns the directory the client keeps its response cache in, which adapters may also use
    /// for scratch state of their own.
    #[must_use]
    pub fn cache_dir(&self) -> &std::path::Path {
        &self.inner.cache_dir
    }

    /// The state of `host`, built lazily and shared across clones.
    fn host(&self, host: &str) -> Arc<Host> {
        let opts = &self.inner.opts;
        let mut hosts = self.inner.hosts.lock();
        hosts
            .entry(host.to_string())
            .or_insert_with(|| {
                let interval = opts
                    .per_host_min_interval
                    .get(host)
                    .copied()
                    .unwrap_or_default();
                Arc::new(Host::new(opts.per_host_concurrency, interval))
            })
            .clone()
    }

    /// Performs a `GET` of `url`, honoring the cache `ttl`, offline/fresh modes, `ETag`
    /// revalidation, and 429/5xx backoff.
    ///
    /// Resolution order: an offline build serves a cached non-error copy or fails with
    /// [`CoreError::OfflineMiss`]; otherwise a fresh cached hit short-circuits; otherwise the
    /// request goes out under the per-host concurrency cap, backing off from a throttling host for
    /// up to [`HttpOptions::retry_for`] and falling back to a stale cached copy when the network
    /// fails.
    /// An online build with [`HttpOptions::fresh`] set has no cached copy to serve, revalidate or
    /// fall back to.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::OfflineMiss`] for an offline cache miss; [`CoreError::Transient`] if a
    /// network failure has no stale cache to fall back on, or if the host keeps answering 429 or a
    /// 5xx past the retry budget, naming the URL and the last status.
    pub async fn get(&self, url: &str, ttl: Duration) -> Result<HttpResponse, CoreError> {
        let get = RequestKind::Get {
            accept: None,
            require_body: false,
            require_date: false,
        };
        let (response, _) = self.request(url, url, ttl, get, false).await?;
        Ok(response)
    }

    /// Requests one of the formats in `accept` from an index that can return signed links.
    ///
    /// Only the origin and a digest of the response reach the trace.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::get`].
    pub async fn get_index(
        &self,
        url: &reqwest::Url,
        accept: &str,
        ttl: Duration,
    ) -> Result<HttpResponse, CoreError> {
        let get = RequestKind::Get {
            accept: Some(accept),
            require_body: true,
            require_date: false,
        };
        let origin = url.origin().ascii_serialization();
        let Delivered {
            response,
            network_status,
        } = self
            .request_inner(url.as_str(), &origin, url.as_str(), ttl, get)
            .await?;
        cooldown_core::trace::summarized_artifact(
            cooldown_core::trace::ArtifactSource::Http {
                key: &origin,
                status: response.status,
                from_cache: response.from_cache,
                stale: response.stale,
                network_status,
            },
            response.body.as_bytes(),
        );
        Ok(response)
    }

    /// Performs a `GET` of a listing that the server splits into pages, of which `url` is the
    /// first, as [`get`](Self::get) does for a single document.
    ///
    /// `read` gets the number and the body of each page, and says which items to keep and where the
    /// next page is.
    /// The delivered body is a JSON array of those items.
    /// It is cached and replaced as a whole: a new item moves others to later pages, so pages
    /// fetched at different times do not continue each other.
    ///
    /// The requests carry `token` as their bearer token, if there is one.
    /// Each token has a cached copy of its own, and nothing stores or shows the token.
    ///
    /// # Errors
    ///
    /// Returns the errors of `read` and [`get`](Self::get), and [`CoreError::Config`] for a URL
    /// without a host.
    pub async fn get_pages(
        &self,
        url: &str,
        token: Option<&str>,
        ttl: Duration,
        read: &ReadPage<'_>,
    ) -> Result<HttpResponse, CoreError> {
        let invalid = || CoreError::Config("a registry URL is not valid".to_owned());
        let mut key = reqwest::Url::parse(url).map_err(|_| invalid())?;
        if let Some(token) = token {
            key.set_username(token).map_err(|()| invalid())?;
        }
        // The document at `url` itself is the first page.
        key.set_fragment(Some("pages"));
        let get = RequestKind::Pages { token, read };
        let (response, _) = self.request(url, key.as_str(), ttl, get, false).await?;
        Ok(response)
    }

    /// Performs a `GET` of `url` as [`get`](Self::get) does, for a document whose body can never
    /// be blank.
    ///
    /// A successful response with a blank body is a server fault, not an answer: it is retried
    /// like a transport failure and never cached, and a blank copy already in the cache is never
    /// served.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`get`](Self::get), and [`CoreError::Transient`] when the retry
    /// still yields a blank body and no usable cached copy remains.
    pub async fn get_document(&self, url: &str, ttl: Duration) -> Result<HttpResponse, CoreError> {
        let get = RequestKind::Get {
            accept: None,
            require_body: true,
            require_date: false,
        };
        let (response, _) = self.request(url, url, ttl, get, false).await?;
        Ok(response)
    }

    /// Performs a `GET` of `url` as [`get_document`](Self::get_document) does, for a document
    /// fetched for the instant its [`last_modified`](HttpResponse::last_modified) names.
    ///
    /// A successful response without a usable `Last-Modified` is delivered but never cached, and
    /// a cached copy without one is never served, revalidated or used as a fallback, so one
    /// undated answer never stands in for a later dated one.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`get_document`](Self::get_document).
    pub async fn get_dated(&self, url: &str, ttl: Duration) -> Result<HttpResponse, CoreError> {
        let get = RequestKind::Get {
            accept: None,
            require_body: true,
            require_date: true,
        };
        let (response, _) = self.request(url, url, ttl, get, false).await?;
        Ok(response)
    }

    /// Performs a `GET` of `url` as [`get`](Self::get) does, but leaves recording the body in a
    /// compact run trace to the caller.
    ///
    /// The returned [`DeferredBody`] names the source the caller records the body under.
    /// A full trace records the body here, as `get` does, and nothing is deferred.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`get`](Self::get).
    pub async fn get_deferred(
        &self,
        url: &str,
        ttl: Duration,
    ) -> Result<(HttpResponse, Option<DeferredBody>), CoreError> {
        let defer =
            cooldown_core::trace::Detail::current() == Some(cooldown_core::trace::Detail::Compact);
        let get = RequestKind::Get {
            accept: None,
            require_body: false,
            require_date: false,
        };
        self.request(url, url, ttl, get, defer).await
    }

    /// Performs a `POST` of a JSON `body` to `url`, cached like [`get`](Self::get) under a key
    /// derived from the URL *and* the request body.
    ///
    /// The cached entry stores the verbatim request body and is served only when it matches the
    /// outgoing one, so two different queries to one endpoint never alias — not even on a
    /// digest collision (querybatch responses match requests by index, so an aliased response
    /// would misattribute advisories across packages).
    /// Same offline/fresh semantics, per-host cap and pacing, 429/5xx backoff, and stale-cache
    /// fallback; no `ETag` revalidation (conditional requests are a `GET` concept).
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::OfflineMiss`] for an offline cache miss; [`CoreError::Transient`]
    /// if a network failure has no cached copy to fall back on, or if the host keeps answering
    /// 429 or a 5xx past the retry budget, naming the URL and the last status.
    pub async fn post_json(
        &self,
        url: &str,
        body: &str,
        ttl: Duration,
    ) -> Result<HttpResponse, CoreError> {
        let cache_key = format!(
            "{url}#{:016x}",
            cooldown_core::fs::fnv1a_64(&formatdoc! {"
                {url}
                {body}"})
        );
        let (response, _) = self
            .request(url, &cache_key, ttl, RequestKind::PostJson { body }, false)
            .await?;
        Ok(response)
    }

    /// Requests `url`, whose user information only the client sends: the cache names its entry by
    /// a hash of the whole URL, so entries never cross credentials, while the entry, the trace and
    /// errors name the URL without its user information.
    async fn request(
        &self,
        url: &str,
        cache_key: &str,
        ttl: Duration,
        request: RequestKind<'_>,
        defer: bool,
    ) -> Result<(HttpResponse, Option<DeferredBody>), CoreError> {
        let shown = shown_url(url)?;
        let shown_key = shown_url(cache_key)?;
        let span = tracing::info_span!("registry_request", url = %shown, cache_key = %shown_key);
        async {
            if let Some(body) = request.body() {
                cooldown_core::trace::artifact(
                    cooldown_core::trace::ArtifactSource::HttpRequest { url: &shown },
                    body.as_bytes(),
                );
            }
            match self
                .request_inner(url, &shown, cache_key, ttl, request)
                .await
            {
                Ok(Delivered {
                    response,
                    network_status,
                }) => {
                    if defer {
                        let body = DeferredBody {
                            key: shown_key.clone(),
                            status: response.status,
                            from_cache: response.from_cache,
                            stale: response.stale,
                            network_status,
                            span: tracing::Span::current(),
                        };
                        return Ok((response, Some(body)));
                    }
                    cooldown_core::trace::artifact(
                        cooldown_core::trace::ArtifactSource::Http {
                            key: &shown_key,
                            status: response.status,
                            from_cache: response.from_cache,
                            stale: response.stale,
                            network_status,
                        },
                        response.body.as_bytes(),
                    );
                    Ok((response, None))
                }
                Err(err) => {
                    tracing::debug!(error = %err, "registry request failed");
                    Err(err)
                }
            }
        }
        .instrument(span)
        .await
    }

    /// The cached copy that can answer `request`.
    ///
    /// A fresh run has none, not even one to revalidate: a `304` vouches for the `ETag`, and
    /// whoever could write the cache chose the body stored beside it.
    fn cached_copy(&self, cache_key: &str, request: RequestKind<'_>) -> Option<CacheEntry> {
        if self.inner.opts.fresh && !self.inner.opts.offline {
            return None;
        }
        read_entry(&self.inner.cache_dir, cache_key).filter(|entry| {
            request
                .body()
                .is_none_or(|body| entry.request_body.as_deref() == Some(body))
                && !(request.requires_body() && entry.body.trim().is_empty())
                && !(request.requires_date() && entry.last_modified.is_none())
        })
    }

    async fn request_inner(
        &self,
        url: &str,
        shown: &str,
        cache_key: &str,
        ttl: Duration,
        request: RequestKind<'_>,
    ) -> Result<Delivered, CoreError> {
        let cached = self.cached_copy(cache_key, request);

        if self.inner.opts.offline {
            return match cached {
                Some(entry) if entry.status < 400 => {
                    let stale = !cache_is_fresh(&entry, ttl);
                    Ok(Delivered::from_cache(entry, stale))
                }
                _ => Err(CoreError::OfflineMiss(shown.to_owned())),
            };
        }

        if let Some(entry) = &cached
            && entry.status < 400
            && cache_is_fresh(entry, ttl)
        {
            tracing::trace!(
                method = request.method(),
                status = entry.status,
                "cache hit"
            );
            return Ok(Delivered::from_cache(entry.clone(), false));
        }

        let sent = match request {
            RequestKind::Pages { read, .. } => self.send_pages(url, request, read).await,
            RequestKind::Get { .. } | RequestKind::PostJson { .. } => {
                let etag = cached.as_ref().and_then(|entry| entry.etag.as_deref());
                self.send(url, shown, etag, request).await
            }
        };
        match sent {
            Ok(answer) => Ok(self.deliver(cache_key, cached, answer, request)),
            Err(SendError::Unreachable(error)) => stale_or(cached, error),
            Err(SendError::Failed(error)) => Err(error),
        }
    }

    /// Requests each page of a listing from the first, at `url`, to the last that `read` asks for,
    /// and joins what it keeps.
    async fn send_pages(
        &self,
        url: &str,
        request: RequestKind<'_>,
        read: &ReadPage<'_>,
    ) -> Result<Answer, SendError> {
        let mut items = Vec::new();
        let mut url = url.to_owned();
        for number in 1.. {
            let answer = self.send(&url, &shown_url(&url)?, None, request).await?;
            if !(200..300).contains(&answer.status) {
                return Ok(answer);
            }
            let page = read(number, &answer.body)?;
            items.extend(page.items);
            match page.next {
                Some(next) => url = next,
                None => break,
            }
        }
        Ok(Answer {
            status: 200,
            body: serde_json::Value::Array(items).to_string(),
            etag: None,
            last_modified: None,
        })
    }

    /// Requests `url`, revalidating the cached copy with this `etag`, until the server answers or
    /// the retry budget is spent.
    async fn send(
        &self,
        url: &str,
        shown: &str,
        etag: Option<&str>,
        request: RequestKind<'_>,
    ) -> Result<Answer, SendError> {
        let host = reqwest::Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_string))
            .unwrap_or_else(|| "unknown".to_string());
        let state = self.host(&host);
        let mut budget = Budget::new(self.inner.opts.retry_for);
        let mut attempt = 0;
        let mut refused = None;
        let mut transport_failure = None;
        loop {
            let Some(permit) = state.admit(&mut budget).await? else {
                // A connection failure whose retry never started stays one, with its stale
                // fallback, whatever held the retry back.
                if let Some(error) = transport_failure {
                    return Err(SendError::Unreachable(error));
                }
                let status = refused.unwrap_or(429);
                return Err(gave_up(shown, status, budget.retry_for).into());
            };
            transport_failure = None;
            attempt += 1;
            tracing::debug!(host, method = request.method(), attempt, "http request");
            match self.fetch_once(url, shown, etag, request).await {
                Ok(answer) => {
                    tracing::trace!(status = answer.status, "http response");
                    return Ok(answer);
                }
                Err(FetchError::Backoff {
                    retry_after,
                    status,
                }) => {
                    let delay = refusal_delay(retry_after, attempt);
                    let resume = Instant::now() + delay;
                    // Only a 429 speaks for the whole host: a 5xx can be one broken document.
                    // The pause starts before the permit is released, so no queued request slips
                    // in, and it holds even when this request gives up.
                    if status == 429 {
                        state.pause_until(resume);
                    }
                    // ast-grep-ignore: no-explicit-drop
                    drop(permit);
                    if resume > budget.deadline() {
                        return Err(gave_up(shown, status, budget.retry_for).into());
                    }
                    tracing::debug!(host, status, ?delay, "host refused; backing off");
                    refused = Some(status);
                    if status != 429 {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(resume)).await;
                    }
                }
                // Both registry GETs and advisory query POSTs are safe to retry because the latter
                // is a read-only query despite its transport verb.
                Err(FetchError::Transient(error))
                    if attempt == 1
                        && Instant::now() + TRANSPORT_RETRY_DELAY <= budget.deadline() =>
                {
                    // The retry delay holds no request slot, so other requests run meanwhile.
                    // ast-grep-ignore: no-explicit-drop
                    drop(permit);
                    tracing::debug!(host, error = %error, "transient transport failure; retrying once");
                    transport_failure = Some(error);
                    tokio::time::sleep(TRANSPORT_RETRY_DELAY).await;
                }
                Err(FetchError::Transient(error)) => return Err(SendError::Unreachable(error)),
                Err(FetchError::Fatal(error)) => return Err(SendError::Failed(error)),
            }
        }
    }

    /// The request to send, which revalidates the cached copy with this `etag`.
    fn outgoing(
        &self,
        url: &str,
        shown: &str,
        etag: Option<&str>,
        request: RequestKind<'_>,
    ) -> reqwest::RequestBuilder {
        // Only a URL with user information is shown as another one.
        let credentialed = request.token().is_some() || shown != url;
        let client = if credentialed {
            &self.inner.credentialed_client
        } else {
            &self.inner.client
        };
        let mut outgoing = match request {
            RequestKind::Get { .. } | RequestKind::Pages { .. } => client.get(url),
            RequestKind::PostJson { body } => client
                .post(url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_string()),
        };
        if let RequestKind::Get {
            accept: Some(accept),
            ..
        } = request
        {
            outgoing = outgoing.header(reqwest::header::ACCEPT, accept);
        }
        if request.uses_etag()
            && let Some(etag) = etag
        {
            outgoing = outgoing.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if let Some(token) = request.token() {
            outgoing = outgoing.bearer_auth(token);
        }
        outgoing
    }

    async fn fetch_once(
        &self,
        url: &str,
        shown: &str,
        etag: Option<&str>,
        request: RequestKind<'_>,
    ) -> Result<Answer, FetchError> {
        let response = self
            .outgoing(url, shown, etag, request)
            .send()
            .await
            .map_err(|error| FetchError::Transient(format!("{shown}: {}", error.without_url())))?;
        let status = response.status().as_u16();

        let last_modified = response
            .headers()
            .get(reqwest::header::LAST_MODIFIED)
            .and_then(|header| header.to_str().ok())
            .and_then(http_date);
        if status == 429 || (500..600).contains(&status) {
            let retry_after = retry_after_delay(
                response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|header| header.to_str().ok()),
                Timestamp::now(),
            );
            return Err(FetchError::Backoff {
                retry_after,
                status,
            });
        }

        let etag = if request.uses_etag() {
            response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|header| header.to_str().ok())
                .map(str::to_string)
        } else {
            None
        };
        // What refuses a page is no part of the listing, so only its status counts.
        let refused_page =
            matches!(request, RequestKind::Pages { .. }) && !(200..300).contains(&status);
        let body = if refused_page {
            String::new()
        } else {
            read_limited_body(response, shown).await?
        };
        if request.requires_body() && (200..300).contains(&status) && body.trim().is_empty() {
            return Err(FetchError::Transient(format!(
                "{shown}: HTTP {status} with an empty body"
            )));
        }
        Ok(Answer {
            status,
            body,
            etag,
            last_modified,
        })
    }

    /// Caches what the server answered and delivers it, or the `cached` copy that a `304` vouches
    /// for.
    fn deliver(
        &self,
        cache_key: &str,
        cached: Option<CacheEntry>,
        answer: Answer,
        request: RequestKind<'_>,
    ) -> Delivered {
        let Answer {
            status,
            body,
            etag,
            last_modified,
        } = answer;
        if request.uses_etag()
            && status == 304
            && let Some(mut entry) = cached
        {
            entry.fetched_at = Timestamp::now().to_string();
            entry.last_modified = last_modified.or(entry.last_modified);
            let _ = write_entry(&self.inner.cache_dir, cache_key, &entry);
            return Delivered {
                response: HttpResponse {
                    answered: true,
                    ..cached_response(entry, false)
                },
                network_status: Some(status),
            };
        }
        if (200..300).contains(&status) && !(request.requires_date() && last_modified.is_none()) {
            let entry = CacheEntry {
                fetched_at: Timestamp::now().to_string(),
                etag,
                status,
                body: body.clone(),
                request_body: request.body().map(str::to_string),
                last_modified,
            };
            let _ = write_entry(&self.inner.cache_dir, cache_key, &entry);
        }
        Delivered {
            response: HttpResponse {
                status,
                body,
                from_cache: false,
                answered: true,
                stale: false,
                last_modified,
            },
            network_status: Some(status),
        }
    }
}

/// The stale cached copy of a request whose connection failed with `error`, unless there is none
/// or the copy is an error.
fn stale_or(cached: Option<CacheEntry>, error: String) -> Result<Delivered, CoreError> {
    match cached {
        Some(entry) if entry.status < 400 => Ok(Delivered::from_cache(entry, true)),
        _ => Err(CoreError::transient(error)),
    }
}

/// What one page of a listing contributes to it (see [`SharedHttp::get_pages`]).
pub struct Page {
    /// The items to keep, in order.
    pub items: Vec<serde_json::Value>,
    /// The URL of the next page to read, unless this one is the last.
    pub next: Option<String>,
}

/// Reads the page with the given number, counted from one, from its body.
pub type ReadPage<'a> = dyn Fn(usize, &str) -> Result<Page, CoreError> + Sync + 'a;

#[derive(Clone, Copy)]
enum RequestKind<'a> {
    /// A `GET`; `require_body` marks a document that is never blank (see
    /// [`SharedHttp::get_document`]), and `require_date` one fetched for its `Last-Modified`
    /// (see [`SharedHttp::get_dated`]).
    Get {
        accept: Option<&'a str>,
        require_body: bool,
        require_date: bool,
    },
    /// A `GET` of each page of a listing (see [`SharedHttp::get_pages`]).
    Pages {
        token: Option<&'a str>,
        read: &'a ReadPage<'a>,
    },
    PostJson {
        body: &'a str,
    },
}

impl<'a> RequestKind<'a> {
    const fn body(self) -> Option<&'a str> {
        match self {
            Self::Get { .. } | Self::Pages { .. } => None,
            Self::PostJson { body } => Some(body),
        }
    }

    const fn method(self) -> &'static str {
        match self {
            Self::Get { .. } | Self::Pages { .. } => "GET",
            Self::PostJson { .. } => "POST",
        }
    }

    const fn token(self) -> Option<&'a str> {
        match self {
            Self::Pages { token, .. } => token,
            Self::Get { .. } | Self::PostJson { .. } => None,
        }
    }

    const fn uses_etag(self) -> bool {
        matches!(self, Self::Get { .. })
    }

    const fn requires_body(self) -> bool {
        matches!(
            self,
            Self::Get {
                require_body: true,
                ..
            }
        )
    }

    const fn requires_date(self) -> bool {
        matches!(
            self,
            Self::Get {
                require_date: true,
                ..
            }
        )
    }
}

/// A delivered body that [`SharedHttp::get_deferred`] left for its caller to record.
pub struct DeferredBody {
    key: String,
    status: u16,
    from_cache: bool,
    stale: bool,
    network_status: Option<u16>,
    /// The request's span, so the record keeps the request's operation as [`SharedHttp::get`]'s
    /// would.
    span: tracing::Span,
}

impl DeferredBody {
    /// Records `body` under the source and request [`SharedHttp::get`] would have recorded it
    /// under: as a summary of its length and digest when `summarize` is set, else in full.
    pub fn record(&self, body: &[u8], summarize: bool) {
        let source = cooldown_core::trace::ArtifactSource::Http {
            key: &self.key,
            status: self.status,
            from_cache: self.from_cache,
            stale: self.stale,
            network_status: self.network_status,
        };
        self.span.in_scope(|| {
            if summarize {
                cooldown_core::trace::summarized_artifact(source, body);
            } else {
                cooldown_core::trace::artifact(source, body);
            }
        });
    }
}

/// A response as [`SharedHttp::request_inner`] delivers it, before it is traced.
struct Delivered {
    response: HttpResponse,
    /// The status the server answered, or `None` when no response came from the network.
    network_status: Option<u16>,
}

impl Delivered {
    fn from_cache(entry: CacheEntry, stale: bool) -> Self {
        Delivered {
            response: cached_response(entry, stale),
            network_status: None,
        }
    }
}

/// What the server answered.
struct Answer {
    status: u16,
    body: String,
    etag: Option<String>,
    last_modified: Option<Timestamp>,
}

fn cached_response(entry: CacheEntry, stale: bool) -> HttpResponse {
    HttpResponse {
        status: entry.status,
        body: entry.body,
        from_cache: true,
        answered: false,
        stale,
        last_modified: entry.last_modified,
    }
}

/// Why a request got no answer.
enum SendError {
    /// The connection failed, so an older copy may stand in.
    Unreachable(String),
    Failed(CoreError),
}

impl From<CoreError> for SendError {
    fn from(error: CoreError) -> Self {
        SendError::Failed(error)
    }
}

enum FetchError {
    Transient(String),
    /// A 429 or 5xx `status`, to be retried after the `Retry-After` the host named, if any.
    Backoff {
        retry_after: Option<Duration>,
        status: u16,
    },
    Fatal(CoreError),
}

/// Parses an HTTP date such as `Fri, 27 Nov 2026 21:39:13 GMT`, or `None` when it is not one.
fn http_date(value: &str) -> Option<Timestamp> {
    jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(value)
        .ok()
}

/// The wait a `Retry-After` header `value` asks for at `now`, in seconds or as an HTTP date.
///
/// The retry budget bounds it, so a host cannot stall a run for longer than the run allows.
fn retry_after_delay(value: Option<&str>, now: Timestamp) -> Option<Duration> {
    let value = value?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let until = http_date(value)?;
    Some(Duration::try_from(until.duration_since(now)).unwrap_or_default())
}

/// The wait before retry number `attempt` of a refused request, whose host asked for `retry_after`.
///
/// The host's `Retry-After` may only lengthen the backoff, so one that keeps answering `0` draws no
/// burst of retries, and the wait stays short enough to schedule.
fn refusal_delay(retry_after: Option<Duration>, attempt: u32) -> Duration {
    let backoff = backoff_delay(attempt);
    retry_after
        .map_or(backoff, |asked| asked.max(backoff))
        .min(MAX_PAUSE)
}

/// The backoff before retry number `attempt` of a refused request, unless the host asks for longer.
///
/// It doubles from [`FIRST_BACKOFF`] up to [`MAX_BACKOFF`], and a random half of it is dropped, so
/// the requests a host refused at once do not all come back at once.
fn backoff_delay(attempt: u32) -> Duration {
    let doubled = FIRST_BACKOFF.saturating_mul(1 << attempt.saturating_sub(1).min(16));
    let half = doubled.min(MAX_BACKOFF) / 2;
    half + jitter(half)
}

/// A random duration from zero up to `max`, to the millisecond.
fn jitter(max: Duration) -> Duration {
    use std::hash::BuildHasher as _;
    // A fresh `RandomState` is randomly seeded, which is all the jitter needs.
    let random = std::collections::hash_map::RandomState::new().hash_one(Instant::now());
    let millis = u64::try_from(max.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(random % millis.saturating_add(1))
}

/// The error of a request to a host that kept refusing it with `status` past the `retry_for`
/// budget, or that is paused for longer.
fn gave_up(shown: &str, status: u16, retry_for: Duration) -> CoreError {
    CoreError::transient(format!(
        "{shown}: HTTP {status}, and the {}s retry budget does not reach the host's next turn",
        retry_for.as_secs()
    ))
}

/// `url` as traces, diagnostics and the cache name it: without its user information, which can
/// hold a credential the configuration put there, such as the token of a `GOPROXY` of
/// `https://user:token@proxy.corp/`.
///
/// It is parsed as the client parses it to send it.
///
/// # Errors
///
/// Returns [`CoreError::Config`] for a URL the client cannot parse, which names none of it, since
/// any part could be user information.
pub fn shown_url(url: &str) -> Result<String, CoreError> {
    let mut parsed = reqwest::Url::parse(url)
        .map_err(|error| CoreError::Config(format!("a registry URL is not valid: {error}")))?;
    if parsed.username().is_empty() && parsed.password().is_none() {
        return Ok(url.to_owned());
    }
    // Only a URL without a host has no user information to remove, and this one has some.
    parsed.set_password(None).ok();
    parsed.set_username("").ok();
    Ok(parsed.into())
}

async fn read_limited_body(mut resp: reqwest::Response, shown: &str) -> Result<String, FetchError> {
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|error| FetchError::Transient(format!("{shown}: {}", error.without_url())))?
    {
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(FetchError::Fatal(CoreError::Parse(format!(
                "response body for {shown} exceeds {} MiB",
                MAX_RESPONSE_BYTES / 1024 / 1024
            ))));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|error| {
        FetchError::Fatal(CoreError::Parse(format!(
            "response body for {shown} is not valid UTF-8: {error}"
        )))
    })
}

fn cache_is_fresh(entry: &CacheEntry, ttl: Duration) -> bool {
    let Some(fetched) = entry.fetched_at() else {
        return false;
    };
    let now = Timestamp::now();
    let age = now.as_second().saturating_sub(fetched.as_second());
    // A negative age means the entry was fetched "in the future" (clock skew); treat it as not
    // fresh. `try_from` both drops that case and converts without a sign-loss cast.
    u64::try_from(age).is_ok_and(|secs| secs < ttl.as_secs())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use indoc::{formatdoc, indoc};

    /// A recorded URL keeps everything but its user information, and one the client could not
    /// parse keeps none of what could be.
    #[test]
    fn shown_urls_keep_no_user_information() {
        for (url, shown) in [
            (
                "https://user:token@proxy.corp/mod/@v/list",
                "https://proxy.corp/mod/@v/list",
            ),
            (
                r#"https://user:to ken"x@proxy.corp/mod/@v/list"#,
                "https://proxy.corp/mod/@v/list",
            ),
            ("https://token@[::1]:8080/x?q=a", "https://[::1]:8080/x?q=a"),
            (
                "https://search.maven.org/solrsearch/select?q=g:x&rows=200",
                "https://search.maven.org/solrsearch/select?q=g:x&rows=200",
            ),
        ] {
            assert_eq!(super::shown_url(url).ok().as_deref(), Some(shown), "{url}");
        }
        let refused = super::shown_url("https://user:pa'ss@proxy.example:wrong/");
        assert!(refused.is_err_and(|error| !error.to_string().contains("pa'ss")));
    }

    fn cache_entry() -> CacheEntry {
        CacheEntry {
            fetched_at: "2026-06-18T00:00:00Z".into(),
            etag: None,
            status: 200,
            body: "cached".into(),
            request_body: None,
            last_modified: None,
        }
    }

    #[tokio::test]
    async fn fresh_mode_does_not_fallback_to_stale_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = "http://127.0.0.1:1/test";
        write_entry(dir.path(), url, &cache_entry()).expect("cache entry");
        let http = SharedHttp::new(
            dir.path(),
            HttpOptions {
                fresh: true,
                request_timeout: Duration::from_millis(100),
                ..Default::default()
            },
        )
        .expect("shared http");

        let result = http.get(url, Duration::ZERO).await;
        std::assert_matches!(result, Err(CoreError::Transient(_)));
    }

    #[tokio::test]
    async fn non_fresh_mode_can_fallback_to_stale_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = "http://127.0.0.1:1/test";
        write_entry(dir.path(), url, &cache_entry()).expect("cache entry");
        let http = SharedHttp::new(
            dir.path(),
            HttpOptions {
                fresh: false,
                request_timeout: Duration::from_millis(100),
                ..Default::default()
            },
        )
        .expect("shared http");

        let response = http.get(url, Duration::ZERO).await.expect("stale fallback");
        assert!(response.from_cache);
        assert_eq!(response.body, "cached");
    }

    /// A lone transport flicker (connection dropped mid-request) must not fail the run: the
    /// request is retried once and the second attempt's response is returned as a normal fetch.
    #[tokio::test]
    async fn transient_transport_failure_is_retried_once() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            // First connection: accepted and dropped without a response — the transport flicker.
            listener.accept().await.expect("first connection");
            // Second connection: a minimal 200.
            let (mut second, _) = listener.accept().await.expect("second connection");
            let mut buf = [0u8; 1024];
            let _ = second.read(&mut buf).await;
            let _ = second
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                .await;
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let http = SharedHttp::new(dir.path(), HttpOptions::default()).expect("shared http");

        let url = format!("http://{addr}/index");
        let response = http.get(&url, Duration::ZERO).await.expect("retried fetch");
        assert_eq!(response.body, "ok");
        assert!(!response.from_cache);
    }

    #[test]
    fn a_paced_host_spaces_its_turns_by_the_interval() {
        let mut budget = Budget::new(Duration::from_hours(1));
        let paced = Host::new(1, Duration::from_millis(50));
        let started = Instant::now();
        assert!(matches!(paced.turn(&mut budget), Turn::Go));
        let Turn::Wait(next) = paced.turn(&mut budget) else {
            panic!("a second turn within the interval waits");
        };
        assert!(next >= started + Duration::from_millis(50));
        // An unpaced host admits every request that holds a permit.
        let free = Host::new(1, Duration::ZERO);
        assert!(matches!(free.turn(&mut budget), Turn::Go));
        assert!(matches!(free.turn(&mut budget), Turn::Go));
    }

    #[test]
    fn only_configured_hosts_are_paced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let http = SharedHttp::new(dir.path(), HttpOptions::default()).expect("shared http");
        // The built-in default paces GitHub (strict budget) but leaves CDN-backed registries free.
        assert_eq!(http.host("api.github.com").interval, Duration::from_secs(1));
        assert_eq!(http.host("index.crates.io").interval, Duration::ZERO);
    }

    /// A pacing wait past a running budget fails the request too, while a request whose budget has
    /// not started waits for its turn like any other.
    #[test]
    fn a_pacing_wait_past_a_running_budget_refuses_a_turn() {
        let paced = Host::new(1, Duration::from_secs(1));
        assert!(matches!(
            paced.turn(&mut Budget::new(Duration::ZERO)),
            Turn::Go
        ));
        let mut running = Budget::new(Duration::from_millis(500));
        running.deadline();
        assert!(matches!(paced.turn(&mut running), Turn::GiveUp));
        assert!(matches!(
            paced.turn(&mut Budget::new(Duration::ZERO)),
            Turn::Wait(_)
        ));
    }

    /// A request whose budget runs waits for a busy host's slot only until its deadline.
    #[tokio::test]
    async fn a_running_budget_bounds_the_wait_for_a_slot() {
        let host = Host::new(1, Duration::ZERO);
        let _busy = host.permits.acquire().await.expect("the only slot");
        let mut budget = Budget::new(Duration::from_millis(100));
        budget.deadline();

        let admitted = tokio::time::timeout(Duration::from_secs(5), host.admit(&mut budget))
            .await
            .expect("the wait ends at the deadline")
            .expect("admission");
        assert!(admitted.is_none());
    }

    /// A pause longer than a request's budget fails it without sending, and a pause within the
    /// budget only delays it.
    #[test]
    fn a_pause_past_the_budget_refuses_a_turn() {
        let host = Host::new(1, Duration::ZERO);
        let now = Instant::now();
        host.pause_until(now + Duration::from_secs(10));
        assert!(matches!(
            host.turn(&mut Budget::new(Duration::from_secs(5))),
            Turn::GiveUp
        ));
        let Turn::Wait(until) = host.turn(&mut Budget::new(Duration::from_mins(1))) else {
            panic!("a pause within the budget delays the turn");
        };
        assert!(until >= now + Duration::from_secs(10));
    }

    /// Serves `responses` in order, one per connection, each after its delay, and records when
    /// each request arrived.
    async fn scripted_server(
        responses: Vec<(Duration, &'static str)>,
    ) -> (std::net::SocketAddr, Arc<Mutex<Vec<Instant>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let arrivals = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&arrivals);
        tokio::spawn(async move {
            for (delay, response) in responses {
                let (mut stream, _) = listener.accept().await.expect("connection");
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                recorded.lock().push(Instant::now());
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        (addr, arrivals)
    }

    const THROTTLED: &str = indoc! {"
        HTTP/1.1 429 Too Many Requests\r
        retry-after: 1\r
        content-length: 0\r
        connection: close\r
        \r
    "};
    const OK: &str = indoc! {"
        HTTP/1.1 200 OK\r
        content-length: 2\r
        connection: close\r
        \r
        ok"};

    /// A host that refuses one request makes every request to it wait out the pause, including
    /// one already queued for the host's only permit, so no request keeps the throttle in force.
    #[tokio::test]
    async fn a_refusal_holds_every_request_to_the_host() {
        // The refusal leaves the host 300 ms after the first request arrives, with a one-second
        // `Retry-After`.
        let (addr, arrivals) = scripted_server(vec![
            (Duration::from_millis(300), THROTTLED),
            (Duration::ZERO, OK),
            (Duration::ZERO, OK),
        ])
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let http = SharedHttp::new(
            dir.path(),
            HttpOptions {
                per_host_concurrency: 1,
                ..Default::default()
            },
        )
        .expect("shared http");

        let (a, b) = (format!("http://{addr}/a"), format!("http://{addr}/b"));
        let (first, second) =
            tokio::join!(http.get(&a, Duration::ZERO), http.get(&b, Duration::ZERO));

        assert_eq!(first.expect("served").body, "ok");
        assert_eq!(second.expect("served").body, "ok");
        // Both later requests reached the host only after the pause, measured where they arrived.
        let arrivals = arrivals.lock().clone();
        let [refused, later @ ..] = arrivals.as_slice() else {
            panic!("{arrivals:?}");
        };
        assert_eq!(later.len(), 2, "{arrivals:?}");
        for arrival in later {
            assert!(
                *arrival >= *refused + Duration::from_millis(1300),
                "{arrivals:?}"
            );
        }
    }

    /// A `Retry-After` too large to schedule fails the request within its budget instead of
    /// overflowing the clock.
    #[tokio::test]
    async fn a_retry_after_past_any_budget_fails_at_once() {
        let (addr, _) = scripted_server(vec![(
            Duration::ZERO,
            indoc! {"
                HTTP/1.1 429 Too Many Requests\r
                retry-after: 99999999999\r
                content-length: 0\r
                connection: close\r
                \r
            "},
        )])
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let http = SharedHttp::new(dir.path(), HttpOptions::default()).expect("shared http");

        let error = http
            .get(&format!("http://{addr}/a"), Duration::ZERO)
            .await
            .expect_err("a pause past the budget");
        assert!(error.to_string().contains("HTTP 429"), "{error}");
    }

    /// A backoff that would outlast the retry budget fails the request at once, naming the budget.
    #[tokio::test]
    async fn a_backoff_past_the_budget_fails_at_once() {
        let (addr, arrivals) = scripted_server(vec![(Duration::ZERO, THROTTLED)]).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let http = SharedHttp::new(
            dir.path(),
            HttpOptions {
                retry_for: Duration::ZERO,
                ..Default::default()
            },
        )
        .expect("shared http");

        let started = Instant::now();
        let error = http
            .get(&format!("http://{addr}/a"), Duration::ZERO)
            .await
            .expect_err("no budget to retry");
        assert!(started.elapsed() < Duration::from_secs(1), "{error}");
        assert!(
            error
                .to_string()
                .contains("HTTP 429, and the 0s retry budget does not reach the host's next turn"),
            "{error}"
        );
        assert_eq!(arrivals.lock().len(), 1);
    }

    /// The POST cache never serves a response for a *different* request body, even when the
    /// digest in the cache key collides — the stored verbatim body is the identity check, so a
    /// forged or colliding entry is a miss, not a hit.
    #[tokio::test]
    async fn post_cache_validates_the_request_body_not_just_the_digest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = "http://127.0.0.1:1/v1/querybatch";
        let body = r#"{"queries":[{"package":{"name":"a"}}]}"#;
        let cache_key = format!(
            "{url}#{:016x}",
            cooldown_core::fs::fnv1a_64(&formatdoc! {"
                {url}
                {body}"})
        );
        // An entry filed under this request's key but recording a different request body — the
        // shape a 64-bit digest collision (or a tampered file) would produce.
        let mut entry = cache_entry();
        entry.request_body = Some("something else".to_string());
        write_entry(dir.path(), &cache_key, &entry).expect("cache entry");
        let offline = HttpOptions {
            offline: true,
            ..Default::default()
        };
        let http = SharedHttp::new(dir.path(), offline.clone()).expect("shared http");
        let miss = http.post_json(url, body, Duration::from_hours(1)).await;
        std::assert_matches!(miss, Err(CoreError::OfflineMiss(_)));

        // The genuine entry (matching request body) is served.
        entry.request_body = Some(body.to_string());
        write_entry(dir.path(), &cache_key, &entry).expect("cache entry");
        let http = SharedHttp::new(dir.path(), offline).expect("shared http");
        let hit = http
            .post_json(url, body, Duration::from_hours(1))
            .await
            .expect("cache hit");
        assert!(hit.from_cache);
        assert_eq!(hit.body, "cached");
    }

    /// A blank success for a document is retried, never cached, and a blank copy already cached
    /// is never served (#216: Maven Central's search sometimes answers 200 with no body).
    #[tokio::test]
    async fn a_blank_document_is_retried_and_never_cached() {
        let (base, hits) = serve(
            Duration::ZERO,
            |hit, _| {
                if hit == 0 { ok("") } else { ok("{}") }
            },
        )
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("{base}/doc");
        let mut blank = cache_entry();
        blank.body = "  ".to_string();
        write_entry(dir.path(), &url, &blank).expect("cache entry");
        let http = SharedHttp::new(dir.path(), HttpOptions::default()).expect("shared http");

        let response = http
            .get_document(&url, Duration::from_hours(1))
            .await
            .expect("retried fetch");

        assert_eq!(response.body, "{}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        let cached = read_entry(dir.path(), &url).expect("cached entry");
        assert_eq!(cached.body, "{}");
    }

    /// A server that keeps answering a document with a blank body never replaces the good copy
    /// already cached, which serves as the stale fallback instead.
    #[tokio::test]
    async fn a_persistently_blank_document_keeps_the_cached_copy() {
        let (base, hits) = serve(Duration::ZERO, |_, _| ok("")).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("{base}/doc");
        write_entry(dir.path(), &url, &cache_entry()).expect("cache entry");
        let http = SharedHttp::new(dir.path(), HttpOptions::default()).expect("shared http");

        let response = http
            .get_document(&url, Duration::ZERO)
            .await
            .expect("stale fallback");

        assert!(response.stale, "{response:?}");
        assert_eq!(response.body, "cached");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        let cached = read_entry(dir.path(), &url).expect("cached entry");
        assert_eq!(cached.body, "cached");
    }

    /// Keeps the words of a page but `secret`, and goes on to the next of the two pages at `base`.
    fn words(base: &str) -> impl Fn(usize, &str) -> Result<Page, CoreError> + Sync {
        let next = format!("{base}/2");
        move |number, body| {
            let words = body.split_whitespace().filter(|word| *word != "secret");
            Ok(Page {
                items: words.map(serde_json::Value::from).collect(),
                next: (number == 1).then(|| next.clone()),
            })
        }
    }

    /// The pages of a listing are one document: a page that cannot be had leaves the cached copy as
    /// it was, and that copy serves only when the server cannot be reached.
    #[tokio::test]
    async fn a_listing_is_fetched_and_cached_as_a_whole() -> Result<(), CoreError> {
        let state = Arc::new(Mutex::new((ok("c b"), ok("a"))));
        let pages = state.clone();
        let (base, hits) = serve(Duration::ZERO, move |_, head| {
            let (first, second) = &*pages.lock();
            let page = if head.starts_with("get /2 ") {
                second
            } else {
                first
            };
            page.clone()
        })
        .await;
        let read = words(&base);
        let cache = tempfile::tempdir()?;
        let http = SharedHttp::new(cache.path(), HttpOptions::default())?;
        let get = |ttl| http.get_pages(&base, None, ttl, &read);
        let hour = Duration::from_hours(1);
        let old = r#"["c","b","a"]"#;

        assert_eq!(get(hour).await?.body, old);
        let copy = get(hour).await?;
        assert_eq!((copy.body.as_str(), copy.answered), (old, false));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);

        // The first page has a new item, but the connection fails on the second.
        *state.lock() = (ok("d c"), String::new());
        let fallback = get(Duration::ZERO).await?;
        assert_eq!((fallback.body.as_str(), fallback.stale), (old, true));

        // The server refuses the second page, and its explanation breaks off.
        let refusal = ok("secret explanation").replace("200 OK", "403 Forbidden");
        let refusal = refusal.replace(" explanation", "");
        *state.lock() = (ok("d c"), refusal);
        let refused = get(Duration::ZERO).await?;
        assert_eq!((refused.status, refused.body.as_str()), (403, ""));
        assert_eq!(get(hour).await?.body, old);

        *state.lock() = (ok("d c"), ok("b a"));
        assert_eq!(get(Duration::ZERO).await?.body, r#"["d","c","b","a"]"#);
        assert_eq!(get(hour).await?.body, r#"["d","c","b","a"]"#);
        Ok(())
    }

    /// What one token may read is served to no request without it, and neither the cache nor the
    /// trace holds a token or what was not kept of a page.
    #[tokio::test]
    async fn each_token_has_its_own_pages() -> Result<(), CoreError> {
        let (base, hits) = serve(Duration::ZERO, |_, head| {
            let known = ["first", "second"].into_iter();
            let mut known = known.filter(|token| head.contains(&format!("bearer {token}-token")));
            ok(&format!("{} secret", known.next().unwrap_or("anyone")))
        })
        .await;
        let read = words(&base);
        let cache = tempfile::tempdir()?;
        let http = SharedHttp::new(cache.path(), HttpOptions::default())?;
        let observed = Observed::default();
        let _subscriber = observed.install();

        for _ in 0..2 {
            for (token, kept) in [
                (Some("first-token"), r#"["first","first"]"#),
                (Some("second-token"), r#"["second","second"]"#),
                (None, r#"["anyone","anyone"]"#),
            ] {
                let pages = http.get_pages(&base, token, Duration::from_hours(1), &read);
                assert_eq!(pages.await?.body, kept);
            }
        }

        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 6);
        assert_eq!(observed.http_sources().len(), 6);
        let mut written = vec![serde_json::Value::from(observed.0.lock().clone()).to_string()];
        for entry in std::fs::read_dir(cache.path().join("http"))? {
            written.push(std::fs::read_to_string(entry?.path())?);
        }
        assert_eq!(written.len(), 4);
        for text in written {
            assert!(
                !text.contains("-token") && !text.contains("secret"),
                "{text}"
            );
        }
        Ok(())
    }

    /// A credential reaches the server it is for and no other, however often that one redirects.
    #[tokio::test]
    async fn a_credential_stays_on_its_server() -> Result<(), CoreError> {
        let redirect = |to: &str| {
            formatdoc! {"
                HTTP/1.1 302 Found\r
                location: {to}\r
                content-length: 0\r
                connection: close\r
                \r
            "}
        };
        let (elsewhere, hits) = serve(Duration::ZERO, move |_, head| {
            assert!(!head.contains("authorization"));
            redirect("/again")
        })
        .await;
        let elsewhere = elsewhere.replace("127.0.0.1", "localhost");
        let (base, _) = serve(Duration::ZERO, move |_, _| redirect(&elsewhere)).await;
        let cache = tempfile::tempdir()?;
        let http = SharedHttp::new(cache.path(), HttpOptions::default())?;

        let read = words(&base);
        let pages = http.get_pages(&base, Some("s3cr3t"), Duration::ZERO, &read);
        assert_eq!(pages.await?.status, 302);
        let url = base.replace("http://", "http://user:s3cr3t@");
        assert_eq!(http.get(&url, Duration::ZERO).await?.status, 302);

        // One request each, which the other server answered with a redirect of its own.
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        Ok(())
    }

    /// Serves each request on a loopback port with the raw HTTP response `reply` builds, after
    /// `delay`, and counts the requests it receives.
    ///
    /// `reply` gets the zero-based request number and the lowercased request head.
    /// Every answer closes its connection, so the count is also the number of round trips.
    pub(crate) async fn serve(
        delay: Duration,
        reply: impl Fn(usize, &str) -> String + Send + Sync + 'static,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let reply = Arc::new(reply);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let hit = counter.fetch_add(1, Ordering::SeqCst);
                let reply = reply.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => head.extend_from_slice(&buf[..read]),
                        }
                    }
                    let head = String::from_utf8_lossy(&head).to_lowercase();
                    tokio::time::sleep(delay).await;
                    let _ = stream.write_all(reply(hit, &head).as_bytes()).await;
                });
            }
        });
        (base, hits)
    }

    pub(crate) fn ok(body: &str) -> String {
        formatdoc! {"
            HTTP/1.1 200 OK\r
            etag: \"v1\"\r
            content-length: {}\r
            connection: close\r
            \r
            {body}", body.len()}
    }

    /// Answers `304` to a request revalidating the `"v1"` copy and `200` with `body` otherwise,
    /// like a registry whose document has not changed.
    fn unchanged_document(body: &'static str) -> impl Fn(usize, &str) -> String {
        move |_, head| {
            if head.contains(r#"if-none-match: "v1""#) {
                indoc! {"
                    HTTP/1.1 304 Not Modified\r
                    etag: \"v1\"\r
                    connection: close\r
                    \r
                "}
                .to_string()
            } else {
                ok(body)
            }
        }
    }

    fn hits(counter: &std::sync::atomic::AtomicUsize) -> usize {
        counter.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Each zero-TTL request revalidates its cached copy with the registry: the client never
    /// treats an earlier response as fresh beyond its TTL.
    #[tokio::test]
    async fn sequential_zero_ttl_requests_each_revalidate() {
        let (base, counter) = serve(Duration::ZERO, unchanged_document("doc")).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let http = SharedHttp::new(dir.path(), HttpOptions::default()).expect("shared http");
        let url = format!("{base}/semver");

        let first = http.get(&url, Duration::ZERO).await.expect("download");
        let second = http.get(&url, Duration::ZERO).await.expect("revalidation");

        // The second request reached the server, which answered `304` for the cached copy.
        assert_eq!(hits(&counter), 2);
        assert!(!first.from_cache);
        assert!(second.from_cache && !second.stale);
        assert_eq!(second.body, "doc");
    }

    /// A `--fresh` run downloads a document although its cached copy is recent and the registry
    /// would call it unchanged, so a body planted beside the current `ETag` is never served.
    #[tokio::test]
    async fn fresh_mode_never_revalidates_a_cached_copy() {
        let (base, counter) = serve(Duration::ZERO, unchanged_document("doc")).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("{base}/doc");
        let mut planted = cache_entry();
        planted.etag = Some(r#""v1""#.to_string());
        planted.fetched_at = Timestamp::now().to_string();
        write_entry(dir.path(), &url, &planted).expect("cache entry");
        let http = SharedHttp::new(
            dir.path(),
            HttpOptions {
                fresh: true,
                ..Default::default()
            },
        )
        .expect("shared http");

        let response = http
            .get(&url, Duration::from_hours(1))
            .await
            .expect("download");

        assert_eq!(hits(&counter), 1);
        assert!(!response.from_cache);
        assert_eq!(response.body, "doc");
        // The download replaces the planted copy for later runs.
        let cached = read_entry(dir.path(), &url).expect("cached entry");
        assert_eq!(cached.body, "doc");
    }

    /// A response's `Last-Modified` header survives the cache: a `304` that omits it and an
    /// offline read both deliver the header the original download carried.
    #[tokio::test]
    async fn last_modified_is_carried_through_the_cache() {
        const STAMP: &str = "Fri, 27 Nov 2026 21:39:13 GMT";
        let (base, counter) = serve(Duration::ZERO, |_, head| {
            if head.contains(r#"if-none-match: "v1""#) {
                indoc! {"
                    HTTP/1.1 304 Not Modified\r
                    etag: \"v1\"\r
                    connection: close\r
                    \r
                "}
                .to_string()
            } else {
                formatdoc! {"
                    HTTP/1.1 200 OK\r
                    etag: \"v1\"\r
                    last-modified: {STAMP}\r
                    content-length: 3\r
                    connection: close\r
                    \r
                    pom"}
            }
        })
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("{base}/a.pom");
        let http = SharedHttp::new(dir.path(), HttpOptions::default()).expect("shared http");

        let download = http.get(&url, Duration::ZERO).await.expect("download");
        let revalidated = http.get(&url, Duration::ZERO).await.expect("revalidation");
        let offline = SharedHttp::new(
            dir.path(),
            HttpOptions {
                offline: true,
                ..Default::default()
            },
        )
        .expect("shared http");
        let cached = offline.get(&url, Duration::ZERO).await.expect("cached");

        // Both network reads reached the server; the offline read did not.
        assert_eq!(hits(&counter), 2);
        assert!(revalidated.from_cache && cached.from_cache);
        let uploaded: Timestamp = "2026-11-27T21:39:13Z".parse().expect("a timestamp");
        for response in [download, revalidated, cached] {
            assert_eq!(response.last_modified, Some(uploaded), "{response:?}");
        }
    }

    /// A dated document whose first answer lacks `Last-Modified` is neither cached nor offered
    /// for revalidation, so the next request downloads it again and gets the date.
    #[tokio::test]
    async fn an_undated_answer_never_stands_in_for_a_dated_document() {
        const STAMP: &str = "Fri, 27 Nov 2026 21:39:13 GMT";
        let (base, counter) = serve(Duration::ZERO, |hit, head| {
            if head.contains("if-none-match") {
                indoc! {"
                    HTTP/1.1 304 Not Modified\r
                    etag: \"v1\"\r
                    connection: close\r
                    \r
                "}
                .to_string()
            } else if hit == 0 {
                ok("pom")
            } else {
                formatdoc! {"
                    HTTP/1.1 200 OK\r
                    etag: \"v1\"\r
                    last-modified: {STAMP}\r
                    content-length: 3\r
                    connection: close\r
                    \r
                    pom"}
            }
        })
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("{base}/a.pom");
        let http = SharedHttp::new(dir.path(), HttpOptions::default()).expect("shared http");

        let undated = http
            .get_dated(&url, Duration::from_hours(1))
            .await
            .expect("first answer");
        // The undated answer left nothing in the cache.
        assert!(read_entry(dir.path(), &url).is_none());
        let dated = http
            .get_dated(&url, Duration::from_hours(1))
            .await
            .expect("second answer");

        // Within the TTL the second request still reached the server, without a validator, and
        // its full answer carries the date and is cached.
        assert_eq!(undated.last_modified, None);
        assert_eq!(hits(&counter), 2);
        assert!(!dated.from_cache, "{dated:?}");
        let uploaded: Timestamp = "2026-11-27T21:39:13Z".parse().expect("a timestamp");
        assert_eq!(dated.last_modified, Some(uploaded));
        let cached = read_entry(dir.path(), &url).expect("cached entry");
        assert_eq!(cached.last_modified, Some(uploaded));
    }

    /// A response fetched through a URL with user information, such as a `GOPROXY` with a token,
    /// is cached for that exact URL and served again online and offline, while no cache file holds
    /// the credential: the entry records the URL without it.
    #[tokio::test]
    async fn a_credentialed_url_is_cached_without_its_credential() -> Result<(), CoreError> {
        let (base, counter) = serve(Duration::ZERO, unchanged_document("doc")).await;
        let dir = tempfile::tempdir()?;
        let shown = format!("{base}/doc");
        let url = shown.replacen("http://", "http://user:cache-secret@", 1);
        let http = SharedHttp::new(dir.path(), HttpOptions::default())?;

        // The second request is a cache hit that never reaches the server.
        let first = http.get(&url, Duration::from_hours(1)).await?;
        let second = http.get(&url, Duration::from_hours(1)).await?;
        assert!(!first.from_cache && second.from_cache, "{second:?}");
        assert_eq!(hits(&counter), 1);

        // The entry records the URL without its user information, and no file holds the token.
        for file in std::fs::read_dir(dir.path().join("http"))? {
            let text = std::fs::read_to_string(file?.path())?;
            assert!(!text.contains("cache-secret"), "{text}");
            assert!(text.contains(&shown), "{text}");
        }

        // Offline, the entry is found for its own credential and for no other.
        let offline = SharedHttp::new(
            dir.path(),
            HttpOptions {
                offline: true,
                ..Default::default()
            },
        )?;
        let cached = offline.get(&url, Duration::from_hours(1)).await?;
        assert!(cached.from_cache && !cached.stale, "{cached:?}");
        assert_eq!(cached.body, "doc");
        let other = url.replacen("cache-secret", "other-secret", 1);
        let miss = offline.get(&other, Duration::from_hours(1)).await;
        std::assert_matches!(miss, Err(CoreError::OfflineMiss(_)));
        Ok(())
    }

    /// Offline mode serves the cache or fails with an offline miss, and never sends a request.
    #[tokio::test]
    async fn offline_mode_never_touches_the_network() {
        let (base, counter) = serve(Duration::ZERO, unchanged_document("doc")).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let cached_url = format!("{base}/cached");
        write_entry(dir.path(), &cached_url, &cache_entry()).expect("cache entry");
        let http = SharedHttp::new(
            dir.path(),
            HttpOptions {
                offline: true,
                ..Default::default()
            },
        )
        .expect("shared http");

        // An aged entry is served as stale rather than revalidated, twice.
        for _ in 0..2 {
            let response = http.get(&cached_url, Duration::ZERO).await.expect("cached");
            assert!(response.from_cache && response.stale);
        }
        let miss = http.get(&format!("{base}/missing"), Duration::ZERO).await;
        std::assert_matches!(miss, Err(CoreError::OfflineMiss(_)));
        assert_eq!(hits(&counter), 0);
    }

    /// The `trace_event` payloads of the run trace, as a recorder at the compact detail sees them.
    #[derive(Clone, Default)]
    struct Observed(Arc<Mutex<Vec<serde_json::Value>>>);

    impl Observed {
        fn install(&self) -> tracing::dispatcher::DefaultGuard {
            use tracing_subscriber::prelude::*;
            let filter = tracing_subscriber::filter::filter_fn(|metadata| {
                metadata.target() == cooldown_core::trace::TARGET
                    && *metadata.level() <= tracing::Level::DEBUG
            });
            tracing::dispatcher::set_default(&tracing::Dispatch::new(
                tracing_subscriber::registry().with(self.clone().with_filter(filter)),
            ))
        }

        /// The sources of the HTTP artifacts recorded so far, in order.
        fn http_sources(&self) -> Vec<serde_json::Value> {
            self.0
                .lock()
                .iter()
                .filter(|event| event["kind"] == "artifact_started")
                .map(|event| event["source"].clone())
                .filter(|source| source["kind"] == "http")
                .collect()
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Observed {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Payload(Option<serde_json::Value>);
            impl tracing::field::Visit for Payload {
                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    if field.name() == "trace_event" {
                        self.0 = serde_json::from_str(value).ok();
                    }
                }
                fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
            }
            let mut payload = Payload(None);
            event.record(&mut payload);
            if let Some(payload) = payload.0 {
                self.0.lock().push(payload);
            }
        }
    }

    /// The trace tells a revalidation from a download: after a `304` the delivered cached copy
    /// keeps its `200`, and `networkStatus` carries the server's `304`.
    #[tokio::test]
    async fn the_trace_records_the_status_the_server_returned() {
        let (base, _) = serve(Duration::ZERO, unchanged_document("doc")).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let http = SharedHttp::new(dir.path(), HttpOptions::default()).expect("shared http");
        let url = format!("{base}/semver");
        let observed = Observed::default();
        let _subscriber = observed.install();

        // Download, revalidate, then serve the copy from cache within its TTL.
        http.get(&url, Duration::ZERO).await.expect("download");
        http.get(&url, Duration::ZERO).await.expect("revalidation");
        http.get(&url, Duration::from_hours(1))
            .await
            .expect("cache hit");

        let sources = observed.http_sources();
        assert_eq!(sources.len(), 3);
        // The download
        assert_eq!(sources[0]["status"], 200);
        assert_eq!(sources[0]["networkStatus"], 200);
        assert_eq!(sources[0]["fromCache"], false);
        // The revalidation
        assert_eq!(sources[1]["status"], 200);
        assert_eq!(sources[1]["networkStatus"], 304);
        assert_eq!(sources[1]["fromCache"], true);
        // The cache hit, which never reached the server
        assert_eq!(sources[2]["status"], 200);
        assert!(sources[2].get("networkStatus").is_none());
        assert_eq!(sources[2]["fromCache"], true);
    }

    #[test]
    fn last_modified_takes_only_http_dates() {
        let uploaded: Timestamp = "2026-11-27T21:39:13Z".parse().expect("a timestamp");
        assert_eq!(http_date("Fri, 27 Nov 2026 21:39:13 GMT"), Some(uploaded));
        assert_eq!(http_date("2026-11-27"), None);
    }

    #[test]
    fn retry_after_takes_seconds_or_an_http_date() {
        let now: Timestamp = "2026-12-15T07:28:00Z".parse().expect("a timestamp");
        assert_eq!(
            retry_after_delay(Some("3"), now),
            Some(Duration::from_secs(3))
        );
        assert_eq!(
            retry_after_delay(Some("Tue, 15 Dec 2026 07:29:30 GMT"), now),
            Some(Duration::from_secs(90))
        );
        // A date already past asks for no wait.
        assert_eq!(
            retry_after_delay(Some("Wed, 21 Oct 2015 07:28:00 GMT"), now),
            Some(Duration::ZERO)
        );
        assert_eq!(retry_after_delay(Some("soon"), now), None);
        assert_eq!(retry_after_delay(None, now), None);
    }

    #[test]
    fn backoff_doubles_up_to_its_ceiling_with_jitter() {
        for (attempt, ceiling) in [(1, 1), (2, 2), (3, 4), (7, 60), (40, 60)] {
            let ceiling = Duration::from_secs(ceiling);
            let delay = backoff_delay(attempt);
            assert!(
                delay >= ceiling / 2 && delay <= ceiling,
                "{attempt}: {delay:?}"
            );
        }
    }
}
