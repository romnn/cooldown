use crate::proxy::{GoProxy, readable};
use crate::semver;
use cooldown_core::{
    CandidateScope, CoreError, Dependency, MajorKey, PackageId, PackageRegistry, RawRelease,
    Release, ReleaseFilter, ReleaseOrder, ReleaseQuality, Result, UpdateKind, Version,
};
use std::{cmp::Ordering, time::Duration};

const MAJOR_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Classify a version string into a [`ReleaseQuality`].
#[must_use]
pub(super) fn classify_quality(version: &str) -> ReleaseQuality {
    if semver::is_pseudo(version) {
        ReleaseQuality::Pseudo
    } else if !semver::prerelease(version).is_empty() {
        ReleaseQuality::Prerelease
    } else if semver::is_incompatible(version) {
        ReleaseQuality::Incompatible
    } else {
        ReleaseQuality::Stable
    }
}

/// The `MajorKey` for a module *path* — the `/vN` suffix (`""` for v0/v1/+incompatible base
/// paths).
pub(super) fn major_key_for_path(path: &str) -> MajorKey {
    MajorKey(semver::split_path_version(path).path_major)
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
fn is_selectable(version: &str, current: &str) -> bool {
    semver::is_valid(version)
        && (semver::is_incompatible(current) || !semver::is_incompatible(version))
}

/// Classify a set of source-tagged raw releases into ordered, deduped [`Release`]s: assign quality
/// and `kind_from_current`, derive each release's `MajorKey` from the path it came from, sort by
/// semver, dedupe by canonical version, and assign a within-package order token. Pure (no I/O), so
/// the adapter's classification logic is unit-testable without network.
#[must_use]
pub(super) fn build_releases(current: &str, raw: Vec<(String, RawRelease)>) -> Vec<Release> {
    let mut releases: Vec<Release> = raw
        .into_iter()
        .filter(|(_, release)| is_selectable(release.version.as_str(), current))
        .map(|(path, release)| {
            let version = release.version.as_str();
            Release {
                version: release.version.clone(),
                order: ReleaseOrder(Vec::new()),
                major: major_key_for_path(&path),
                major_number: semver::major_number(version),
                kind_from_current: classify_kind(current, version),
                beyond_declared_bound: false,
                beyond_latest_tag: false,
                needs_rust: None,
                published_at: release.published_at,
                yanked: release.yanked,
                quality: classify_quality(version),
            }
        })
        .collect();

    // Deduplicate by canonical version (the same tag can appear from base + a /vN probe). Within
    // an equal-canonical group, sort a release that HAS a publish time ahead of one that does
    // not, so `dedup_by` (which keeps the first) preserves the dated record.
    releases.sort_by(|a, b| {
        semver::compare(a.version.as_str(), b.version.as_str())
            .then_with(|| a.published_at.is_none().cmp(&b.published_at.is_none()))
    });
    releases.dedup_by(|a, b| {
        semver::canonical_version(a.version.as_str())
            == semver::canonical_version(b.version.as_str())
    });
    for (index, release) in releases.iter_mut().enumerate() {
        // `index` is a release index, which cannot realistically approach `u32::MAX`; saturate
        // rather than truncate so the big-endian order token stays monotonic.
        let order = u32::try_from(index).unwrap_or(u32::MAX);
        release.order = ReleaseOrder(order.to_be_bytes().to_vec());
    }
    cooldown_core::debug_assert_sorted(&releases);
    releases
}

pub(super) async fn releases(
    proxy: &GoProxy,
    dep: &Dependency,
    candidates: CandidateScope,
    go_versions: Option<&[String]>,
) -> Result<Vec<Release>> {
    let module = &dep.package.name;
    let current = dep.current.as_str();

    // The module's own-path version set: prefer what Go itself reports (`go list -m -versions`),
    // which already omits the ancient pre-module and `+incompatible` tags a module-aware module would
    // never resolve to (k8s.io/client-go lists only its `v0.x` line, not `v1.5.2` or
    // `v11.0.0+incompatible`). Fall back to the proxy's raw `@v/list` (then `@latest`) when Go reports
    // no versions for this module (or its probe failed) so discovery still works.
    let mut own_versions = match go_versions {
        Some(versions) if !versions.is_empty() => versions.to_vec(),
        _ => {
            let mut listed = proxy.list(module).await?;
            if listed.is_empty()
                && let Some(latest) = proxy.latest(module).await?
            {
                listed.push(latest.version);
            }
            listed
        }
    };
    // No answer about a tag that Go would not select can change the result.
    own_versions.retain(|version| is_selectable(version, current));
    let own_path = own_path_releases(proxy, module, current, own_versions).await?;
    // (source_path, raw_release) across the module's own path and discovered higher majors.
    let mut raw: Vec<(String, RawRelease)> = own_path
        .into_iter()
        .map(|release| (module.clone(), release))
        .collect();
    // The other majors of a private module are private too, whether or not `GONOPROXY` names them.
    if candidates == CandidateScope::AllowCrossMajor && !proxy.is_unproxied(module) {
        let mut cross_paths = discover_major_paths(proxy, module).await?;
        // Lower majors too, so `fix --major` can cross a major boundary downward.
        cross_paths.extend(discover_lower_major_paths(proxy, module).await?);
        for path in cross_paths {
            let package = PackageId::new(super::GO_ID, path.clone(), dep.package.registry.clone());
            for release in proxy.releases(&package, &dep.current).await? {
                raw.push((path.clone(), release));
            }
        }
    }

    let mut raw = drop_foreign_declarations(proxy, dep, current, raw).await?;

    // Ensure the current pin is present so the core can locate its order.
    if !raw
        .iter()
        .any(|(_, release)| release.version.as_str() == current)
    {
        let time = proxy.release_date(module, current).await?;
        raw.push((
            module.clone(),
            RawRelease {
                version: dep.current.clone(),
                published_at: time,
                yanked: false,
                artifacts: Vec::new(),
            },
        ));
    }

    Ok(build_releases(current, raw))
}

/// `raw` without the releases whose `go.mod` declares a module path other than the one they are
/// listed under.
///
/// Go refuses such a version ("module declares its path as … but was required as …"), so it can
/// never land, and planning must pick the newest version that can.
/// A path change need not be permanent, so every release planning can select is checked: on the
/// dependency's own path, the versions from `oldest` up; on another major's path, all of them.
///
/// Nothing is dropped unless the current version's `go.mod` declares the dependency's own path.
/// A module served under another path, such as a fork a `replace` points at, keeps its upstream's
/// `module` line in every version, and Go accepts that.
/// A version with no clear module declaration stays for Go to judge at apply time.
/// A failed lookup leaves the set of candidates uncertain and stops planning for this module.
async fn drop_foreign_declarations(
    proxy: &GoProxy,
    dep: &Dependency,
    oldest: &str,
    raw: Vec<(String, RawRelease)>,
) -> Result<Vec<(String, RawRelease)>> {
    let module = dep.package.name.as_str();
    let checked = |path: &str, release: &RawRelease| {
        let selectable =
            path != module || semver::compare(release.version.as_str(), oldest) != Ordering::Less;
        selectable && release.version != dep.current
    };
    // An up-to-date module has nothing to check, so it costs no request.
    if !raw.iter().any(|(path, release)| checked(path, release)) {
        return Ok(raw);
    }
    if !declares_own_path(proxy, dep).await? {
        return Ok(raw);
    }
    let checks = raw.iter().map(|(path, release)| async move {
        Ok(checked(path, release) && is_foreign(proxy, path, release.version.as_str()).await?)
    });
    let foreign: Vec<Result<bool>> = futures::future::join_all(checks).await;
    let mut kept = Vec::with_capacity(raw.len());
    for (entry, foreign) in raw.into_iter().zip(foreign) {
        if !foreign? {
            kept.push(entry);
        }
    }
    Ok(kept)
}

/// Whether the `go.mod` of the locked `dep` declares the path it is required under.
async fn declares_own_path(proxy: &GoProxy, dep: &Dependency) -> Result<bool> {
    let module = dep.package.name.as_str();
    let declared = readable(proxy.declared_path(module, dep.current.as_str()).await)?;
    Ok(declared.as_deref() == Some(module))
}

/// Whether the `go.mod` of `path` at `version` declares another path.
async fn is_foreign(proxy: &GoProxy, path: &str, version: &str) -> Result<bool> {
    let declared = readable(proxy.declared_path(path, version).await)?;
    Ok(declared.is_some_and(|declared| declared != path))
}

/// Dates the versions between the graph floor of `dep` and its locked one, newest first, until one
/// that `wanted` accepts has `matured`, and returns whether one has.
///
/// [`releases`] leaves these without a date, since only a rollback reads them.
/// Its answer is kept for the whole run, while the floor drops as `fix` moves other modules.
pub(super) async fn date_older(
    proxy: &GoProxy,
    dep: &Dependency,
    releases: &mut [Release],
    wanted: &ReleaseFilter<'_>,
    matured: &ReleaseFilter<'_>,
) -> Result<bool> {
    let module = dep.package.name.as_str();
    let own_path = major_key_for_path(module);
    let above_floor = |release: &Release| {
        dep.graph_floor.as_ref().is_none_or(|floor| {
            semver::compare(release.version.as_str(), floor.as_str()) != Ordering::Less
        })
    };
    let candidates = releases
        .iter_mut()
        .rev()
        .take_while(|release| above_floor(release))
        .filter(|release| release.major == own_path && wanted(release));
    for release in candidates {
        release.published_at = proxy.release_date(module, release.version.as_str()).await?;
        let version = release.version.as_str();
        if matured(release)
            && (!declares_own_path(proxy, dep).await?
                || !is_foreign(proxy, module, version).await?)
        {
            return Ok(true);
        }
        release.published_at = None;
    }
    Ok(false)
}

/// Build the module's own-path [`RawRelease`]s, fetching publish times only for the `current`
/// version and newer ones, the only candidates of an update.
///
/// Fetching `.info` for every historical tag just to discard it is what turned a many-versioned
/// module — the Azure SDK submodules carry ~100 tags each — into a ~100-request burst per module that
/// tripped the proxy's rate limit on a cold cache and surfaced as spurious `error` rows. Older
/// versions are still listed (untimed) so semver ordering and the current pin's position in the
/// release set stay intact, and [`date_older`] dates them for a rollback.
async fn own_path_releases(
    proxy: &GoProxy,
    module: &str,
    current: &str,
    versions: Vec<String>,
) -> Result<Vec<RawRelease>> {
    let (to_time, untimed): (Vec<String>, Vec<String>) = versions
        .into_iter()
        .partition(|version| semver::compare(version, current) != Ordering::Less);
    let mut releases = proxy.releases_for(module, to_time).await?;
    releases.extend(untimed.into_iter().map(|version| RawRelease {
        version: Version::new(version),
        published_at: None,
        yanked: false,
        artifacts: Vec::new(),
    }));
    Ok(releases)
}

pub(super) fn classify_kind(current: &str, candidate: &str) -> Option<UpdateKind> {
    use UpdateKind::{Major, Minor, Patch};
    if !semver::is_valid(current) || !semver::is_valid(candidate) {
        return None;
    }
    if semver::major(current) != semver::major(candidate) {
        Some(Major)
    } else if semver::major_minor(current) != semver::major_minor(candidate) {
        Some(Minor)
    } else {
        Some(Patch)
    }
}

/// The base prefix of a module *path* and the major version the path itself encodes.
struct ModulePathMajor {
    /// The module path without its trailing major-version element — the base other
    /// major-version paths are built from.
    prefix: String,
    /// The numeric major encoded by the path's `/vN` (or `gopkg.in` `.vN`) element;
    /// `1` for a v0/v1/base path with no such element.
    current_major: u32,
}

/// The [`ModulePathMajor`] of a module *path* — major `1` for a v0/v1/base path — or `None` when
/// the path is not a well-formed module path to discover other majors from.
fn path_current_major(module: &str) -> Option<ModulePathMajor> {
    let split = semver::split_path_version(module);
    if !split.well_formed {
        return None;
    }
    let current_major = if split.path_major.is_empty() {
        1
    } else {
        split
            .path_major
            .trim_start_matches(['/', '.'])
            .trim_start_matches('v')
            .parse()
            .unwrap_or(1)
    };
    Some(ModulePathMajor {
        prefix: split.prefix,
        current_major,
    })
}

/// Discover higher major-version module paths (`prefix/v2`, `/v3`, …) for cross-major *upgrade*
/// candidates. Walks up from the current major, stopping after two consecutive misses (or `+8`).
async fn discover_major_paths(proxy: &GoProxy, module: &str) -> Result<Vec<String>> {
    let Some(ModulePathMajor {
        prefix,
        current_major,
    }) = path_current_major(module)
    else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    let mut misses = 0;
    let mut next_major = current_major + 1;
    while misses < 2 && next_major <= current_major + 8 {
        let path = semver::major_path(&prefix, next_major);
        match list_major_discovery_path(proxy, &path).await? {
            Some(list) if !list.is_empty() => {
                found.push(path);
                misses = 0;
            }
            _ => misses += 1,
        }
        next_major += 1;
    }
    Ok(found)
}

/// Discover lower major-version module paths (`prefix/v2`, …, the base `prefix` for v1) so a `fix`
/// downgrade can roll a too-fresh pin back across a major boundary (`/v3` → `/v2`, or `/v2` → the v1
/// base path). The range is bounded by the current major, and a v0/v1 module has no lower path, so
/// this is a no-op for the common case and only probes the rare v2+ module.
async fn discover_lower_major_paths(proxy: &GoProxy, module: &str) -> Result<Vec<String>> {
    let Some(ModulePathMajor {
        prefix,
        current_major,
    }) = path_current_major(module)
    else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for major in (1..current_major).rev() {
        // Go's v1 lives at the base path (`example.com/foo`) with no `/v1` suffix — except gopkg.in,
        // whose v1 is `gopkg.in/pkg.v1`, which `major_path` builds (it only special-cases the base).
        let path = if major == 1 && !prefix.starts_with("gopkg.in/") {
            prefix.clone()
        } else {
            semver::major_path(&prefix, major)
        };
        match list_major_discovery_path(proxy, &path).await? {
            Some(list) if !list.is_empty() => found.push(path),
            _ => {}
        }
    }
    Ok(found)
}

async fn list_major_discovery_path(proxy: &GoProxy, path: &str) -> Result<Option<Vec<String>>> {
    // Major-path discovery is speculative: cooldown does not know whether `vN+1` exists. A genuine
    // absence, a transient failure and an answer that is not cached under `--offline` all mean "do
    // not include this path", so these probes should not be allowed to consume the full registry
    // request timeout.
    match tokio::time::timeout(MAJOR_DISCOVERY_TIMEOUT, proxy.list(path)).await {
        Ok(Ok(list)) => Ok(Some(list)),
        Ok(Err(err @ (CoreError::Transient(_) | CoreError::OfflineMiss(_)))) => {
            tracing::debug!(%path, %err, "major-path discovery probe got no answer; treating as absent");
            Ok(None)
        }
        Ok(Err(err)) => Err(err),
        Err(_) => {
            tracing::debug!(
                %path,
                timeout_ms = MAJOR_DISCOVERY_TIMEOUT.as_millis(),
                "major-path discovery probe timed out; treating as absent"
            );
            Ok(None)
        }
    }
}
