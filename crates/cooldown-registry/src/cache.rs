//! On-disk metadata cache with provenance, plus the monotonic publish-time floor.
//!
//! **Trust hardening:** a cached publish time may never move *earlier* on refresh. A backdated
//! upstream timestamp (an attempt to make a fresh version look mature) is rejected and flagged, not
//! trusted — the stored value only ever ratchets later (younger), the conservative direction.

use crate::http::shown_url;
use cooldown_core::CoreError;
use cooldown_core::fs::{atomic_write, fnv1a_64};
use jiff::Timestamp;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(crate) fn protect_from_prune(cache_dir: &Path) -> Option<std::fs::File> {
    let path = cache_dir.join("maintenance.lock");
    let opened = std::fs::create_dir_all(cache_dir).and_then(|()| {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .or_else(|_| std::fs::File::open(&path))
    });
    match opened.and_then(|file| file.lock_shared().map(|()| file)) {
        Ok(file) => Some(file),
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "cache maintenance protection unavailable");
            None
        }
    }
}

/// The bounded result of pruning disposable HTTP entries.
#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrunedCache {
    /// Old owned entries removed, or selected by a dry run.
    pub files: usize,
    /// Their total size in bytes.
    pub bytes: u64,
    /// Whether a live cache user prevented pruning.
    pub busy: bool,
}

/// Removes old HTTP entries while preserving publication trust and active cache users.
///
/// The maintenance lock is exclusive and non-blocking; a busy cache is skipped.
/// Only correctly named, parseable cache entries are eligible, never symbolic links.
///
/// # Errors
///
/// Returns [`CoreError::Filesystem`] for an unreadable cache directory or failed deletion.
pub fn prune(
    cache_dir: &Path,
    cutoff: std::time::SystemTime,
    dry_run: bool,
) -> Result<PrunedCache, CoreError> {
    let directory = cache_dir.join("http");
    match std::fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Ok(PrunedCache::default()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(PrunedCache::default()),
        Err(err) => return Err(err.into()),
    }
    let Some(_lease) = prune_lease(cache_dir)? else {
        return Ok(PrunedCache {
            busy: true,
            ..PrunedCache::default()
        });
    };
    let mut result = PrunedCache::default();
    for entry in std::fs::read_dir(&directory)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if !entry.file_type()?.is_file()
            || !metadata.modified().is_ok_and(|modified| modified < cutoff)
        {
            continue;
        }
        let path = entry.path();
        let Some(name) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        if path.extension().and_then(|extension| extension.to_str()) != Some("json")
            || name.len() != 16
            || !name.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            continue;
        }
        let bytes = std::fs::read(&path)?;
        // An entry is named for its key, and the URL it records lacks the key's user information,
        // so the name cannot be checked against that URL; every parseable entry here is owned.
        if serde_json::from_slice::<CacheEntry>(&bytes).is_err() {
            continue;
        }
        if !dry_run {
            std::fs::remove_file(&path)?;
        }
        result.files += 1;
        result.bytes = result.bytes.saturating_add(metadata.len());
    }
    Ok(result)
}

/// Tries to exclude active cache clients for adapter-owned disposable cache maintenance.
///
/// A busy cache returns `None`; the returned file keeps exclusive access until dropped.
///
/// # Errors
///
/// Returns the filesystem error when the maintenance file cannot be opened or locked.
pub fn prune_lease(cache_dir: &Path) -> Result<Option<std::fs::File>, CoreError> {
    let lease = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(cache_dir.join("maintenance.lock"))?;
    match lease.try_lock() {
        Ok(()) => Ok(Some(lease)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(err.into()),
    }
}

/// A cached HTTP response with provenance: the URL, when it was fetched, and its `ETag`.
///
/// Serialized one-per-file under the cache directory (see [`read_entry`] and [`write_entry`]).
/// The provenance fields let the [`crate::http`] client decide freshness ([`Self::fetched_at`]
/// against a TTL) and revalidate cheaply with a conditional request ([`Self::etag`]).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CacheEntry {
    /// The absolute URL this entry was fetched from, without user information (see
    /// [`write_entry`]).
    pub url: String,
    /// The fetch instant as an RFC 3339 string; parse it with [`Self::fetched_at`].
    pub fetched_at: String,
    /// The response `ETag`, if the server sent one, used for `If-None-Match` revalidation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// The HTTP status code of the cached response.
    pub status: u16,
    /// The response body as text.
    pub body: String,
    /// For a cached `POST` response, the verbatim request body that produced it.
    ///
    /// The reader validates it against the outgoing body, so the response is never reused for a
    /// different request — the digest folded into the cache key is only a filename
    /// discriminator, and a 64-bit collision cannot alias two queries.
    /// `None` for `GET` entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<String>,
    /// The instant the response's `Last-Modified` header names, if it sent a valid one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<Timestamp>,
}

impl CacheEntry {
    /// Parses [`Self::fetched_at`] into a [`Timestamp`], or `None` if it is unparsable.
    #[must_use]
    pub fn fetched_at(&self) -> Option<Timestamp> {
        self.fetched_at.parse().ok()
    }
}

fn entry_path(cache_dir: &Path, key: &str) -> PathBuf {
    cache_dir
        .join("http")
        .join(format!("{:016x}.json", fnv1a_64(key)))
}

/// Reads the cached [`CacheEntry`] for `key` under `cache_dir`, if present and parseable.
///
/// Returns `None` on a cache miss or any read/parse failure — a missing or corrupt cache file is
/// not an error, it simply means "not cached".
#[must_use]
pub fn read_entry(cache_dir: &Path, key: &str) -> Option<CacheEntry> {
    let path = entry_path(cache_dir, key);
    let bytes = std::fs::read(&path).ok()?;
    let entry: CacheEntry = serde_json::from_slice(&bytes).ok()?;
    // An entry an earlier version wrote records the key itself, user information included, and
    // stays readable until it is next written.
    if entry.url == key || shown_url(key).is_ok_and(|shown| entry.url == shown) {
        Some(entry)
    } else {
        // Neither URL is named, since either can carry a registry credential.
        tracing::warn!(
            path = %path.display(),
            "ignoring cache entry with mismatched URL provenance"
        );
        None
    }
}

/// Writes `entry` to the cache under `cache_dir` as the entry for `key`, creating the `http`
/// subdirectory as needed.
///
/// The file is named for `key`, so two credentials for one URL keep separate entries, while the
/// entry records `key` without its user information as its [`CacheEntry::url`], whatever `entry`
/// holds there, so a shared cache directory carries no credential.
///
/// # Errors
///
/// Returns [`CoreError::Config`] for a `key` that is not a valid URL, [`CoreError::Filesystem`]
/// if the cache directory cannot be created or the file cannot be written, or
/// [`CoreError::Serialization`] if the entry cannot be serialized.
pub fn write_entry(cache_dir: &Path, key: &str, entry: &CacheEntry) -> Result<(), CoreError> {
    let recorded = CacheEntry {
        url: shown_url(key)?,
        ..entry.clone()
    };
    let path = entry_path(cache_dir, key);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(&recorded)
        .map_err(|e| CoreError::Serialization(format!("serialize cache entry: {e}")))?;
    atomic_write(&path, &bytes)
}

/// The outcome of guarding an observed publish time against the monotonic floor.
///
/// Returned by [`PublishStore::guard`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardedTime {
    /// The effective (trusted) publish instant — never earlier than any previously observed one.
    pub effective: Timestamp,
    /// `true` if the upstream value was earlier than the stored floor (a rejected backdating).
    pub backdated: bool,
}

/// A persisted store of the latest-trusted publish instant per key `(package@version@registry)`.
///
/// Loaded once per run with [`Self::load`], updated as publish times are observed
/// ([`Self::guard`]), and flushed with [`Self::save`]. The store is the home of the trust
/// hardening described at the module level: a stored instant only ever ratchets later (younger),
/// never earlier, so a backdated upstream timestamp cannot make a fresh version look mature.
///
/// # Examples
///
/// ```
/// use cooldown_registry::PublishStore;
/// use jiff::Timestamp;
///
/// // A fresh, empty directory: no prior floor, so the first observation is trusted as-is.
/// let dir = std::env::temp_dir().join(format!("cooldown-doctest-{}", std::process::id()));
/// let store = PublishStore::load(&dir);
/// let later: Timestamp = "2026-06-15T00:00:00Z".parse().unwrap();
/// let earlier: Timestamp = "2026-06-01T00:00:00Z".parse().unwrap();
///
/// let first = store.guard("serde@1.0.0", later);
/// assert!(!first.backdated);
///
/// // A later refresh that claims an earlier instant is rejected; the floor holds.
/// let second = store.guard("serde@1.0.0", earlier);
/// assert!(second.backdated);
/// assert_eq!(second.effective, later);
/// ```
pub struct PublishStore {
    path: PathBuf,
    inner: Mutex<HashMap<String, String>>,
}

impl PublishStore {
    /// Loads the store under `cache_dir`, starting empty if it is absent or unreadable.
    ///
    /// A missing or corrupt `publish-times.json` is treated as an empty store rather than an
    /// error: the floor it protects is rebuilt as publish times are re-observed.
    #[must_use]
    pub fn load(cache_dir: &Path) -> Self {
        let path = cache_dir.join("publish-times.json");
        let inner = match std::fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice::<HashMap<String, String>>(&bytes).unwrap_or_else(|error| {
                    tracing::warn!(
                        path = %path.display(),
                        error = %error,
                        "discarding corrupt publish-time store"
                    );
                    HashMap::new()
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "discarding unreadable publish-time store"
                );
                HashMap::new()
            }
        };
        PublishStore {
            path,
            inner: Mutex::new(inner),
        }
    }

    /// Guards an observed publish instant against the stored monotonic floor for `key`.
    ///
    /// The effective value never moves earlier than any previously stored one. This records the
    /// (possibly unchanged) floor and reports, via [`GuardedTime::backdated`], whether the
    /// observation was a rejected backdating.
    ///
    /// A poisoned lock (a thread panicked while holding it) is recovered rather than propagated:
    /// the guarded map is a plain string-to-string table with no cross-entry invariant, so a
    /// partial write cannot leave it inconsistent.
    pub fn guard(&self, key: &str, observed: Timestamp) -> GuardedTime {
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match map.get(key).and_then(|s| s.parse::<Timestamp>().ok()) {
            Some(stored) if stored > observed => GuardedTime {
                effective: stored,
                backdated: true,
            },
            _ => {
                map.insert(key.to_string(), observed.to_string());
                GuardedTime {
                    effective: observed,
                    backdated: false,
                }
            }
        }
    }

    /// Persists the store to `publish-times.json` under the cache directory.
    ///
    /// A poisoned lock is recovered rather than propagated, for the same reason as in
    /// [`Self::guard`]: the guarded map carries no invariant a partial write could break.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Filesystem`] if the cache directory cannot be created or the file
    /// cannot be written, or [`CoreError::Serialization`] if the store cannot be serialized.
    pub fn save(&self) -> Result<(), CoreError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let map = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bytes = serde_json::to_vec_pretty(&*map)
            .map_err(|e| CoreError::Serialization(format!("serialize publish store: {e}")))?;
        atomic_write(&self.path, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_respects_live_clients_and_preserves_publish_trust() -> Result<(), CoreError> {
        let directory = tempfile::tempdir()?;
        let cache = directory.path();
        let entry = CacheEntry {
            url: "https://example.invalid/package".into(),
            fetched_at: "2026-01-01T00:00:00Z".into(),
            etag: None,
            status: 200,
            body: "package data".into(),
            request_body: None,
            last_modified: None,
        };
        write_entry(cache, &entry.url, &entry)?;
        // An entry whose name derives from a credential its recorded URL no longer holds.
        let credentialed = "https://user:token@example.invalid/package";
        write_entry(cache, credentialed, &entry)?;
        let trust = cache.join("publish-times.json");
        std::fs::write(&trust, "trust evidence")?;
        let unrelated = cache.join("http").join("unknown.json");
        std::fs::write(&unrelated, "{}")?;
        let cutoff = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        let client = protect_from_prune(cache);
        assert!(client.is_some());
        assert!(prune(cache, cutoff, false)?.busy);
        drop(client);
        assert_eq!(
            prune(cache, std::time::SystemTime::UNIX_EPOCH, false)?.files,
            0
        );
        assert_eq!(prune(cache, cutoff, true)?.files, 2);
        assert!(entry_path(cache, &entry.url).exists());
        assert_eq!(prune(cache, cutoff, false)?.files, 2);
        assert!(!entry_path(cache, &entry.url).exists());
        assert!(!entry_path(cache, credentialed).exists());
        assert!(trust.exists());
        assert!(unrelated.exists());
        Ok(())
    }

    /// An entry an earlier version wrote, which records its credentialed key verbatim, stays
    /// readable, and writing it again records the key without the credential.
    #[test]
    fn a_legacy_credentialed_entry_stays_readable_until_rewritten() -> Result<(), CoreError> {
        let directory = tempfile::tempdir()?;
        let cache = directory.path();
        let key = "https://user:legacy-secret@proxy.example/mod/@v/list";
        let legacy = CacheEntry {
            url: key.into(),
            fetched_at: "2026-06-17T00:00:00Z".into(),
            etag: None,
            status: 200,
            body: "v1.0.0\n".into(),
            request_body: None,
            last_modified: None,
        };
        let path = entry_path(cache, key);
        std::fs::create_dir_all(cache.join("http"))?;
        std::fs::write(
            &path,
            serde_json::to_vec(&legacy).map_err(std::io::Error::other)?,
        )?;
        let read = read_entry(cache, key).map(|entry| entry.body);
        assert_eq!(read.as_deref(), Some("v1.0.0\n"));

        write_entry(cache, key, &legacy)?;
        assert!(!std::fs::read_to_string(&path)?.contains("legacy-secret"));
        let read = read_entry(cache, key).map(|entry| entry.url);
        assert_eq!(read.as_deref(), Some("https://proxy.example/mod/@v/list"));
        Ok(())
    }

    #[test]
    fn publish_floor_rejects_backdating() {
        let dir = tempfile::tempdir().unwrap();
        let store = PublishStore::load(dir.path());
        let later: Timestamp = "2026-06-15T00:00:00Z".parse().unwrap();
        let earlier: Timestamp = "2026-06-01T00:00:00Z".parse().unwrap();

        let first = store.guard("pkg@v1", later);
        assert!(!first.backdated);
        assert_eq!(first.effective, later);

        // A later refresh claims an earlier time → rejected, floor held, flagged.
        let second = store.guard("pkg@v1", earlier);
        assert!(second.backdated);
        assert_eq!(second.effective, later);
    }

    #[test]
    fn publish_floor_allows_later() {
        let dir = tempfile::tempdir().unwrap();
        let store = PublishStore::load(dir.path());
        let t1: Timestamp = "2026-06-01T00:00:00Z".parse().unwrap();
        let t2: Timestamp = "2026-06-10T00:00:00Z".parse().unwrap();
        store.guard("pkg@v1", t1);
        let g = store.guard("pkg@v1", t2);
        assert!(!g.backdated);
        assert_eq!(g.effective, t2);
    }

    #[test]
    fn cache_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let e = CacheEntry {
            url: "https://example.com/x".into(),
            fetched_at: "2026-06-17T00:00:00Z".into(),
            etag: Some("\"abc\"".into()),
            status: 200,
            body: "hello".into(),
            request_body: None,
            last_modified: None,
        };
        write_entry(dir.path(), &e.url, &e).unwrap();
        let got = read_entry(dir.path(), "https://example.com/x").unwrap();
        assert_eq!(got.body, "hello");
        assert_eq!(got.etag.as_deref(), Some("\"abc\""));
    }

    #[test]
    fn cache_read_rejects_mismatched_url_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let requested = "https://example.com/victim";
        let path = entry_path(dir.path(), requested);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let e = CacheEntry {
            url: "https://example.com/attacker".into(),
            fetched_at: "2026-06-17T00:00:00Z".into(),
            etag: None,
            status: 200,
            body: "poison".into(),
            request_body: None,
            last_modified: None,
        };
        std::fs::write(&path, serde_json::to_vec(&e).unwrap()).unwrap();

        assert!(read_entry(dir.path(), requested).is_none());
    }
}
