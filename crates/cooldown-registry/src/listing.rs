//! Reading a package's version listing, which a cached copy can answer for only in part.
//!
//! A cached listing can show that a version was published, but never that it was not: one published
//! after the copy was fetched is missing from it.
//! A version locked since then is exactly the one a cooldown is there for, so only the registry
//! itself may say that a version is not listed.

use crate::{SharedHttp, ttl};
use cooldown_core::CoreError;
use std::time::Duration;

/// A package's listing as one request delivered it.
#[derive(Debug, Clone)]
pub struct Listing<T> {
    /// The parsed listing.
    pub contents: T,
    /// Whether the registry answered the request
    /// ([`HttpResponse::answered`](crate::HttpResponse::answered)).
    pub answered: bool,
    /// Whether the copy is past its time to live ([`HttpResponse::stale`](crate::HttpResponse::stale)).
    pub stale: bool,
}

impl SharedHttp {
    /// Reads the listing at `url` with `parse`, from a copy cached within [`ttl::LISTING`] if it
    /// [`lists`](Self::listing_with) what the caller looks for.
    ///
    /// `None` when the registry does not know the package.
    ///
    /// # Errors
    ///
    /// Returns the errors of `parse` and [`listing_with`](Self::listing_with), and
    /// [`CoreError::Transient`] for any status other than a success, `404` or `410`.
    pub async fn get_listing<T>(
        &self,
        url: &str,
        parse: impl Fn(&str) -> Result<T, CoreError>,
        lists: impl Fn(&T) -> bool,
    ) -> Result<Option<T>, CoreError> {
        let fetch = |ttl| self.get_page(url, ttl, &parse);
        self.listing_with(url, ttl::LISTING, fetch, lists).await
    }

    /// Reads a listing, or one page of it, at `url` with `parse`, from a copy cached within `ttl`
    /// or else from the registry.
    ///
    /// `None` when the registry does not know the package.
    ///
    /// # Errors
    ///
    /// Returns the errors of `parse` and [`get`](Self::get), and [`CoreError::Transient`] for any
    /// status other than a success, `404` or `410`.
    pub async fn get_page<T>(
        &self,
        url: &str,
        ttl: Duration,
        parse: impl Fn(&str) -> Result<T, CoreError>,
    ) -> Result<Option<Listing<T>>, CoreError> {
        let response = self.get(url, ttl).await?;
        if response.is_not_found() {
            return Ok(None);
        }
        if !response.is_success() {
            let status = response.status;
            return Err(CoreError::transient(format!("{url}: HTTP {status}")));
        }
        Ok(Some(Listing {
            contents: parse(&response.body)?,
            answered: response.answered,
            stale: response.stale,
        }))
    }

    /// Reads the listing of `url` with `fetch`, which takes a cached copy up to the given age.
    ///
    /// A copy within `ttl` serves if it `lists` what the caller looks for, such as a locked
    /// version, and otherwise the registry is asked.
    /// An offline run has no registry to ask, so there any copy serves.
    ///
    /// # Errors
    ///
    /// Returns the errors of `fetch`, and [`CoreError::Transient`] when the registry cannot be
    /// reached and the cached copy does not list what the caller looks for.
    pub async fn listing_with<T, Fetch>(
        &self,
        url: &str,
        ttl: Duration,
        fetch: impl Fn(Duration) -> Fetch,
        lists: impl Fn(&T) -> bool,
    ) -> Result<Option<T>, CoreError>
    where
        Fetch: Future<Output = Result<Option<Listing<T>>, CoreError>>,
    {
        let settled = |listing: &Listing<T>| {
            listing.answered || self.options().offline || lists(&listing.contents)
        };
        let mut listing = fetch(ttl).await?;
        // A copy past its time to live serves only once the registry could not be reached, so
        // asking again would only fail again.
        if listing
            .as_ref()
            .is_some_and(|copy| !settled(copy) && !copy.stale)
        {
            listing = fetch(Duration::ZERO).await?;
        }
        match listing {
            Some(copy) if !settled(&copy) => Err(CoreError::transient(format!(
                "{}: the registry cannot be reached, and the cached copy lacks the locked version",
                crate::shown_url(url)?
            ))),
            listing => Ok(listing.map(|listing| listing.contents)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::tests::{ok, serve};
    use crate::{CacheEntry, HttpOptions, cache::write_entry};
    use jiff::Timestamp;
    use std::sync::atomic::Ordering;

    /// Reads the listing at `url`, whose body names versions, for the `locked` one.
    async fn versions(
        http: &SharedHttp,
        url: &str,
        locked: &str,
    ) -> Result<Option<Vec<String>>, CoreError> {
        let parse = |body: &str| Ok(body.split_whitespace().map(str::to_string).collect());
        let lists = |versions: &Vec<String>| versions.iter().any(|version| version == locked);
        http.get_listing(url, parse, lists).await
    }

    /// A cached copy answers for the versions it lists, and one it lacks costs a single request,
    /// whether the registry has published it since or never did.
    #[tokio::test]
    async fn a_version_the_cached_copy_lacks_is_looked_up_in_the_registry() -> Result<(), CoreError>
    {
        let (base, hits) = serve(Duration::ZERO, |hit, _| {
            ok(if hit == 0 { "1.0.0" } else { "1.0.0 1.1.0" })
        })
        .await;
        let cache = tempfile::tempdir()?;
        let http = SharedHttp::new(cache.path(), HttpOptions::default())?;

        // Each version, whether the listing read for it names it, and the requests made so far.
        for (locked, listed, requests) in [
            ("1.0.0", true, 1),
            ("1.0.0", true, 1),
            ("1.1.0", true, 2),
            ("1.1.0", true, 2),
            ("2.0.0", false, 3),
        ] {
            let versions = versions(&http, &base, locked).await?.unwrap_or_default();
            assert_eq!(
                (
                    versions.iter().any(|version| version == locked),
                    hits.load(Ordering::SeqCst)
                ),
                (listed, requests),
                "{locked}"
            );
        }
        Ok(())
    }

    /// The registry's own answer is final: nothing cached, or `--fresh`, asks it once.
    #[tokio::test]
    async fn a_registry_that_just_answered_is_not_asked_again() -> Result<(), CoreError> {
        for fresh in [false, true] {
            let (base, hits) = serve(Duration::ZERO, |_, _| ok("1.0.0")).await;
            let cache = tempfile::tempdir()?;
            let options = HttpOptions {
                fresh,
                ..HttpOptions::default()
            };
            let http = SharedHttp::new(cache.path(), options)?;

            let versions = versions(&http, &base, "2.0.0").await?;

            assert_eq!(versions, Some(vec!["1.0.0".to_string()]));
            assert_eq!(hits.load(Ordering::SeqCst), 1, "fresh: {fresh}");
        }
        Ok(())
    }

    /// Without the registry, a cached copy of any age still answers for the versions it lists and
    /// leaves the others open, which is an error unless the run is offline by choice.
    #[tokio::test]
    async fn an_unreachable_registry_leaves_a_missing_version_open() -> Result<(), CoreError> {
        const UNREACHABLE: &str = "http://127.0.0.1:1/versions";
        for fetched_at in [Timestamp::now().to_string(), "2026-01-01T00:00:00Z".into()] {
            let cache = tempfile::tempdir()?;
            let copy = CacheEntry {
                fetched_at,
                etag: None,
                status: 200,
                body: "1.0.0".to_string(),
                request_body: None,
                last_modified: None,
            };
            write_entry(cache.path(), UNREACHABLE, &copy)?;
            let http = SharedHttp::new(cache.path(), HttpOptions::default())?;
            let offline = HttpOptions {
                offline: true,
                ..HttpOptions::default()
            };
            let offline = SharedHttp::new(cache.path(), offline)?;

            let copy = Some(vec!["1.0.0".to_string()]);
            assert_eq!(versions(&http, UNREACHABLE, "1.0.0").await?, copy);
            std::assert_matches!(
                versions(&http, UNREACHABLE, "1.1.0").await,
                Err(CoreError::Transient(_))
            );
            assert_eq!(versions(&offline, UNREACHABLE, "1.1.0").await?, copy);
        }
        Ok(())
    }
}
