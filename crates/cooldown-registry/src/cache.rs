//! On-disk metadata cache with provenance, plus the monotonic publish-time floor.
//!
//! **Trust hardening:** a cached publish time may never move *earlier* on refresh. A backdated
//! upstream timestamp (an attempt to make a fresh version look mature) is rejected and flagged, not
//! trusted — the stored value only ever ratchets later (younger), the conservative direction.

use crate::http::shown_url;
use cooldown_core::CoreError;
use cooldown_core::fs::{atomic_write, fnv1a_64, hex_sha256};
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
            || ![16, 64].contains(&name.len())
            || !name.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            continue;
        }
        let bytes = std::fs::read(&path)?;
        let Ok(stored) = serde_json::from_slice::<StoredEntry>(&bytes) else {
            continue;
        };
        // The name's format decides the proof: a SHA-256 name is owned when the entry records it
        // as its fingerprint, and an earlier version's 64-bit name when the URL hashes to it.
        let owned = if name.len() == 64 {
            stored.key_sha256.as_deref() == Some(name)
        } else {
            legacy_entry_path(cache_dir, &stored.url) == path
        };
        if !owned {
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

/// A cached HTTP response with provenance: when it was fetched, and its `ETag`.
///
/// Serialized one-per-file under the cache directory, with the SHA-256 of the key it was cached
/// for (see [`read_entry`] and [`write_entry`]).
/// The provenance fields let the [`crate::http`] client decide freshness ([`Self::fetched_at`]
/// against a TTL) and revalidate cheaply with a conditional request ([`Self::etag`]).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CacheEntry {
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

/// One cache file as [`read_entry`] and [`prune`] read it.
///
/// A key can hold a credential, such as the token of a `GOPROXY` of
/// `https://user:token@proxy.corp/`, so a file records the key only as its SHA-256, which also
/// names the file, and as a URL without user information that serves only to show a reader.
/// An entry an earlier version wrote has no fingerprint: it is named for a 64-bit hash of its key
/// and records the key itself as its URL, user information included.
#[derive(serde::Deserialize)]
struct StoredEntry {
    url: String,
    #[serde(default)]
    key_sha256: Option<String>,
    #[serde(flatten)]
    entry: CacheEntry,
}

/// One cache file as [`write_entry`] writes it, borrowing the response it stores.
#[derive(serde::Serialize)]
struct StoredEntryRef<'a> {
    url: &'a str,
    key_sha256: &'a str,
    #[serde(flatten)]
    entry: &'a CacheEntry,
}

/// What an entry for a key that is not a URL records as its URL, since any part of it could be
/// user information.
const UNPARSABLE_URL: &str = "(not a valid URL)";

fn entry_path(cache_dir: &Path, fingerprint: &str) -> PathBuf {
    cache_dir.join("http").join(format!("{fingerprint}.json"))
}

fn legacy_entry_path(cache_dir: &Path, key: &str) -> PathBuf {
    cache_dir
        .join("http")
        .join(format!("{:016x}.json", fnv1a_64(key)))
}

fn read_stored(path: &Path) -> Option<StoredEntry> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Reads the cached [`CacheEntry`] for `key` under `cache_dir`, if present and parseable.
///
/// An entry an earlier version wrote for `key` is read too, until it is pruned.
///
/// Returns `None` on a cache miss or any read/parse failure — a missing or corrupt cache file is
/// not an error, it simply means "not cached".
#[must_use]
pub fn read_entry(cache_dir: &Path, key: &str) -> Option<CacheEntry> {
    let fingerprint = hex_sha256(key.as_bytes());
    let current = entry_path(cache_dir, &fingerprint);
    // The file's name decides the proof: a file named for the key's SHA-256 must record it, and
    // only an earlier version's file, named for a 64-bit hash, is proven by the URL it records.
    let (path, stored, owned) = if let Some(stored) = read_stored(&current) {
        let owned = stored.key_sha256.as_deref() == Some(fingerprint.as_str());
        (current, stored, owned)
    } else {
        let legacy = legacy_entry_path(cache_dir, key);
        let stored = read_stored(&legacy)?;
        let owned = stored.url == key;
        (legacy, stored, owned)
    };
    if owned {
        Some(stored.entry)
    } else {
        // Neither key is named, since either can carry a registry credential.
        tracing::warn!(
            path = %path.display(),
            "ignoring cache entry cached for another key"
        );
        None
    }
}

/// Writes `entry` to the cache under `cache_dir` as the entry for `key`, creating the `http`
/// subdirectory as needed.
///
/// The file is named for the SHA-256 of `key` and records it, so two credentials for one URL
/// never share an entry, while the only URL it holds is `key` without its user information, so
/// a shared cache directory carries no credential.
///
/// # Errors
///
/// Returns [`CoreError::Filesystem`] if the cache directory cannot be created or the file cannot
/// be written, or [`CoreError::Serialization`] if the entry cannot be serialized.
pub fn write_entry(cache_dir: &Path, key: &str, entry: &CacheEntry) -> Result<(), CoreError> {
    let fingerprint = hex_sha256(key.as_bytes());
    let url = shown_url(key).unwrap_or_else(|_| UNPARSABLE_URL.to_owned());
    let path = entry_path(cache_dir, &fingerprint);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let stored = StoredEntryRef {
        url: &url,
        key_sha256: &fingerprint,
        entry,
    };
    let bytes = serde_json::to_vec_pretty(&stored)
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

    fn response(body: &str) -> CacheEntry {
        CacheEntry {
            fetched_at: "2026-01-01T00:00:00Z".into(),
            etag: None,
            status: 200,
            body: body.into(),
            request_body: None,
            last_modified: None,
        }
    }

    fn path_for(cache: &Path, key: &str) -> PathBuf {
        entry_path(cache, &hex_sha256(key.as_bytes()))
    }

    /// Writes `entry` to `path` recording `url` and the fingerprint `key_sha256`, which an
    /// earlier version's entry lacks.
    fn write_raw(
        path: &Path,
        url: &str,
        key_sha256: Option<&str>,
        entry: &CacheEntry,
    ) -> Result<(), CoreError> {
        let mut legacy = serde_json::to_value(entry).map_err(std::io::Error::other)?;
        if let Some(fields) = legacy.as_object_mut() {
            fields.insert("url".into(), url.into());
            if let Some(key_sha256) = key_sha256 {
                fields.insert("key_sha256".into(), key_sha256.into());
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, legacy.to_string())?;
        Ok(())
    }

    #[test]
    fn prune_respects_live_clients_and_preserves_publish_trust() -> Result<(), CoreError> {
        let directory = tempfile::tempdir()?;
        let cache = directory.path();
        let entry = response("package data");
        let plain = "https://example.invalid/package";
        write_entry(cache, plain, &entry)?;
        let credentialed = "https://user:token@example.invalid/package";
        write_entry(cache, credentialed, &entry)?;
        let legacy = legacy_entry_path(cache, plain);
        write_raw(&legacy, plain, None, &entry)?;
        let trust = cache.join("publish-times.json");
        std::fs::write(&trust, "trust evidence")?;
        let unrelated = cache.join("http").join("unknown.json");
        std::fs::write(&unrelated, "{}")?;
        // Cache-shaped files whose name is not the one their content proves: an earlier entry
        // whose URL hashes to another name, and an entry whose fingerprint is another key's.
        let misnamed_legacy = cache.join("http").join("0123456789abcdef.json");
        write_raw(&misnamed_legacy, plain, None, &entry)?;
        let misnamed = path_for(cache, "https://example.invalid/elsewhere");
        std::fs::copy(path_for(cache, plain), &misnamed)?;
        // Files whose content claims the other naming's proof: an entry with no fingerprint
        // under its key's SHA-256 name, and one under a 64-bit name that records that name as
        // its fingerprint.
        let unproven = "https://example.invalid/unproven";
        write_raw(&path_for(cache, unproven), unproven, None, &entry)?;
        let short_fingerprint = cache.join("http").join("fedcba9876543210.json");
        write_raw(&short_fingerprint, plain, Some("fedcba9876543210"), &entry)?;

        let cutoff = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        let client = protect_from_prune(cache);
        assert!(client.is_some());
        assert!(prune(cache, cutoff, false)?.busy);
        drop(client);
        assert_eq!(
            prune(cache, std::time::SystemTime::UNIX_EPOCH, false)?.files,
            0
        );
        assert_eq!(prune(cache, cutoff, true)?.files, 3);
        assert!(path_for(cache, plain).exists());
        assert_eq!(prune(cache, cutoff, false)?.files, 3);
        // Every owned entry is gone, whether it names a credential or was written earlier.
        assert!(!path_for(cache, plain).exists());
        assert!(!path_for(cache, credentialed).exists());
        assert!(!legacy.exists());
        // Everything else stays.
        assert!(trust.exists());
        assert!(unrelated.exists());
        assert!(misnamed_legacy.exists());
        assert!(misnamed.exists());
        assert!(path_for(cache, unproven).exists());
        assert!(short_fingerprint.exists());
        Ok(())
    }

    /// An entry an earlier version wrote, which records its credentialed key verbatim, stays
    /// readable, and the entry that replaces it records the key without the credential.
    #[test]
    fn a_legacy_credentialed_entry_stays_readable_until_replaced() -> Result<(), CoreError> {
        let directory = tempfile::tempdir()?;
        let cache = directory.path();
        let key = "https://user:legacy-secret@proxy.example/mod/@v/list";
        write_raw(
            &legacy_entry_path(cache, key),
            key,
            None,
            &response("legacy"),
        )?;
        let read = read_entry(cache, key).map(|entry| entry.body);
        assert_eq!(read.as_deref(), Some("legacy"));

        write_entry(cache, key, &response("current"))?;
        let stored = std::fs::read_to_string(path_for(cache, key))?;
        assert!(!stored.contains("legacy-secret"), "{stored}");
        assert!(
            stored.contains("https://proxy.example/mod/@v/list"),
            "{stored}"
        );
        let read = read_entry(cache, key).map(|entry| entry.body);
        assert_eq!(read.as_deref(), Some("current"));
        Ok(())
    }

    /// Two credentials for one URL never share an entry, even when one's file sits where the
    /// other's belongs, as a hash collision or a copied cache file would put it.
    #[test]
    fn an_entry_is_never_read_for_another_credential() -> Result<(), CoreError> {
        let directory = tempfile::tempdir()?;
        let cache = directory.path();
        let first = "https://alice:first@proxy.example/mod/@v/list";
        let second = "https://bob:second@proxy.example/mod/@v/list";
        write_entry(cache, first, &response("first"))?;
        std::fs::copy(path_for(cache, first), path_for(cache, second))?;
        assert!(read_entry(cache, second).is_none());

        // A file without a fingerprint under a key's SHA-256 name proves nothing, even when the
        // URL it records is that key, as a credentialed response restored there would.
        let anonymous = "https://proxy.example/mod/@v/list";
        write_raw(
            &path_for(cache, anonymous),
            anonymous,
            None,
            &response("first"),
        )?;
        assert!(read_entry(cache, anonymous).is_none());

        // An earlier version's entry is checked against the key it records.
        let directory = tempfile::tempdir()?;
        let cache = directory.path();
        write_raw(
            &legacy_entry_path(cache, second),
            first,
            None,
            &response("first"),
        )?;
        assert!(read_entry(cache, second).is_none());
        Ok(())
    }

    /// A key the URL parser rejects is still cached, under a placeholder URL that shows none of
    /// it.
    #[test]
    fn a_key_that_is_not_a_url_is_still_cached() -> Result<(), CoreError> {
        let directory = tempfile::tempdir()?;
        let cache = directory.path();
        let key = "https://user:secret@registry.example #0123456789abcdef";
        write_entry(cache, key, &response("cached"))?;
        let read = read_entry(cache, key).map(|entry| entry.body);
        assert_eq!(read.as_deref(), Some("cached"));
        let stored = std::fs::read_to_string(path_for(cache, key))?;
        assert!(!stored.contains("secret"), "{stored}");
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
            fetched_at: "2026-06-17T00:00:00Z".into(),
            etag: Some("\"abc\"".into()),
            status: 200,
            body: "hello".into(),
            request_body: None,
            last_modified: None,
        };
        write_entry(dir.path(), "https://example.com/x", &e).unwrap();
        let got = read_entry(dir.path(), "https://example.com/x").unwrap();
        assert_eq!(got.body, "hello");
        assert_eq!(got.etag.as_deref(), Some("\"abc\""));
    }

    #[test]
    fn cache_read_rejects_mismatched_url_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let requested = "https://example.com/victim";
        write_raw(
            &legacy_entry_path(dir.path(), requested),
            "https://example.com/attacker",
            None,
            &response("poison"),
        )
        .unwrap();

        assert!(read_entry(dir.path(), requested).is_none());
    }
}
