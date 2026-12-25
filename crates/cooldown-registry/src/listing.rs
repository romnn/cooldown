//! Looking one version up in a registry's version listing.

use crate::http::Freshness;
use cooldown_core::CoreError;
use std::time::Duration;

/// Reads a listing with `fetch`, at first from a copy cached within `ttl`, and looks something up
/// in it with `find`, such as the publish time of a locked version.
///
/// A cached listing can show that a version was published, but never that it was not: one locked
/// after the copy was fetched is missing from it, and that is the version a cooldown is there for.
/// So the registry itself is asked before the answer is `None`, and a registry that cannot be
/// reached is an error.
///
/// `fetch` returns `None` for a package the registry does not know.
/// That is the registry's own answer already, since a 404 is never cached.
///
/// # Errors
///
/// Returns the errors of `fetch`.
pub async fn find_listed<Listing, Found, Fetch>(
    ttl: Duration,
    fetch: impl Fn(Freshness) -> Fetch,
    find: impl Fn(Listing) -> Option<Found>,
) -> Result<Option<Found>, CoreError>
where
    Fetch: Future<Output = Result<Option<Listing>, CoreError>>,
{
    for freshness in [Freshness::Within(ttl), Freshness::Current] {
        let Some(listing) = fetch(freshness).await? else {
            return Ok(None);
        };
        if let Some(found) = find(listing) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: Duration = Duration::from_hours(1);

    /// A cached copy that holds the version answers for it, and one that lacks it has the registry
    /// asked, whose answer is final either way.
    #[tokio::test]
    async fn only_the_registry_says_that_a_version_is_not_listed() -> Result<(), CoreError> {
        // The registry has published 1.1.0 since the copy was cached.
        let fetch = |freshness| async move {
            Ok(Some(match freshness {
                Freshness::Within(_) => vec!["1.0.0"],
                Freshness::Current => vec!["1.0.0", "1.1.0"],
            }))
        };
        let listed_among = |version| {
            find_listed(TTL, fetch, move |listing: Vec<&str>| {
                listing.contains(&version).then_some(listing.len())
            })
        };

        assert_eq!(listed_among("1.0.0").await?, Some(1));
        assert_eq!(listed_among("1.1.0").await?, Some(2));
        assert_eq!(listed_among("2.0.0").await?, None);
        Ok(())
    }

    /// A registry that cannot be reached leaves the question open, which is not an answer.
    #[tokio::test]
    async fn an_unreachable_registry_is_an_error() {
        let fetch = |freshness| async move {
            match freshness {
                Freshness::Within(_) => Ok(Some(vec!["1.0.0"])),
                Freshness::Current => Err(CoreError::transient("unreachable")),
            }
        };
        let find = |listing: Vec<&str>| listing.contains(&"1.1.0").then_some(());

        std::assert_matches!(
            find_listed(TTL, fetch, find).await,
            Err(CoreError::Transient(_))
        );
    }
}
