//! Shared utilities for registry-backed adapters that classify releases and translate common
//! resolver/apply outcomes.

mod driver;
pub mod evidence;
mod scratch;
pub mod tree;
pub use driver::{
    Driver, confidential_output, program_on_path, resolve_program, supervised_output,
    url_redacted_output,
};
pub use scratch::{canonical_path, lexically_normal, outside_project};

use camino::Utf8Path;
use cooldown_core::{
    Change, CoreError, LockStatus, LockVerifyReport, MajorKey, MemberRef, ProjectMutationJournal,
    RawRelease, Release, ReleaseOrder, ReleaseQuality, Result, SkipReason, Skipped, UpdateKind,
    Version,
};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::BuildHasher;

/// Normalizes a Python distribution name per PEP 503: lowercase, with every run of `-`, `_`, and
/// `.` collapsed to a single `-`.
///
/// Lockfiles may preserve the author's spelling (`Django`, `jupyter_server`) while advisory
/// databases (OSV's `PyPI` ecosystem) store the normalized form — matching either side
/// unnormalized silently loses every advisory for such a package.
///
/// # Examples
///
/// ```
/// use cooldown_adapter_util::pep503_normalize;
///
/// assert_eq!(pep503_normalize("Django"), "django");
/// assert_eq!(pep503_normalize("jupyter_server"), "jupyter-server");
/// assert_eq!(pep503_normalize("ruamel.yaml.clib"), "ruamel-yaml-clib");
/// ```
#[must_use]
pub fn pep503_normalize(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut previous_separator = false;
    for ch in name.chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !previous_separator {
                normalized.push('-');
            }
            previous_separator = true;
        } else {
            normalized.extend(ch.to_lowercase());
            previous_separator = false;
        }
    }
    normalized
}

/// The parser options for a YAML lockfile of any size.
///
/// The default budget caps events, nodes and scalar bytes at totals a large lock can legitimately
/// exceed, and a breach would surface as a spurious parse failure.
/// The lock is a project-local file, so these caps are lifted, while the structural guards on
/// nesting depth and alias amplification stay.
#[must_use]
pub fn lock_yaml_options() -> serde_saphyr::Options {
    let mut options = serde_saphyr::Options::default();
    if let Some(budget) = options.budget.as_mut() {
        budget.max_events = usize::MAX;
        budget.max_nodes = usize::MAX;
        budget.max_total_scalar_bytes = usize::MAX;
    }
    options
}

/// The workspace `roots` that reach `target` through the resolved dependency graph — directly or
/// transitively — for attributing a transitive dependency to the members that pull it in.
///
/// `edges` are `(from, to)` pairs meaning "`from` depends on `to`". A breadth-first walk over the
/// reversed adjacency from `target` visits every node that can reach it; the `roots` among those are
/// returned. `target` itself is excluded, so a dependency is never attributed to itself even when it
/// is a root. The visited set bounds the walk, so dependency cycles are safe. Tool-agnostic: any
/// adapter that can express its resolved graph as edges gets transitive "used by" attribution.
#[must_use]
pub fn reaching_roots<'a, S: BuildHasher>(
    edges: impl IntoIterator<Item = (&'a str, &'a str)>,
    roots: &HashSet<&'a str, S>,
    target: &'a str,
) -> Vec<&'a str> {
    // Reverse adjacency: each node's *dependents*, so a BFS from `target` walks back to its requirers.
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
    for (from, to) in edges {
        dependents.entry(to).or_default().push(from);
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<&str> = VecDeque::from([target]);
    let mut roots_reaching = Vec::new();
    while let Some(node) = queue.pop_front() {
        if !seen.insert(node) {
            continue;
        }
        if node != target && roots.contains(node) {
            roots_reaching.push(node);
        }
        if let Some(preds) = dependents.get(node) {
            queue.extend(preds.iter().copied());
        }
    }
    roots_reaching
}

/// Map the workspace roots reaching `target` to sorted, deduplicated [`MemberRef`]s via `member_of`,
/// which resolves a graph node id to its `(name, path)` (returning `None` for non-member nodes). The
/// shared shape behind every adapter's transitive "used by" attribution.
#[must_use]
pub fn reaching_members<'a, S: BuildHasher>(
    edges: impl IntoIterator<Item = (&'a str, &'a str)>,
    roots: &HashSet<&'a str, S>,
    target: &'a str,
    member_of: impl Fn(&str) -> Option<MemberRef>,
) -> Vec<MemberRef> {
    let mut members: Vec<MemberRef> = reaching_roots(edges, roots, target)
        .into_iter()
        .filter_map(member_of)
        .collect();
    members.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
    members.dedup();
    members
}

/// Ecosystem-specific version operations used to classify registry releases for the core.
#[derive(Clone, Copy)]
pub struct RegistryVersionClassifier {
    /// Whether a registry version string belongs in the release set.
    pub is_valid: fn(&str) -> bool,
    /// The ecosystem's ascending version order.
    pub compare: fn(&str, &str) -> Ordering,
    /// The opaque compatibility line used by the ordinary major gate.
    pub major_key: fn(&str) -> MajorKey,
    /// The numeric major ordinal used by package `max-major`.
    pub major_number: fn(&str) -> Option<u64>,
    /// The update kind relative to the locked version.
    pub classify_kind: fn(&str, &str) -> Option<UpdateKind>,
    /// Stable, prerelease, pseudo-version, or ecosystem-specific release quality.
    pub classify_quality: fn(&str) -> ReleaseQuality,
}

/// Build sorted, deduplicated releases for a versioned registry-backed adapter.
///
/// `classifier` supplies the ecosystem-specific version semantics while this function performs the
/// shared core-model projection and ordering-token assignment.
#[must_use]
pub fn build_registry_releases(
    current: &str,
    raw: Vec<RawRelease>,
    classifier: RegistryVersionClassifier,
) -> Vec<Release> {
    // A requirement can spell a release in fewer digits than its registry (`61` for `61.0.0`), and
    // callers look the current version up by its own spelling.
    let respell = (classifier.is_valid)(current)
        && raw
            .iter()
            .all(|release| release.version.as_str() != current);
    let mut releases: Vec<Release> = raw
        .into_iter()
        .filter(|release| (classifier.is_valid)(release.version.as_str()))
        .map(|release| {
            let version =
                if respell && (classifier.compare)(release.version.as_str(), current).is_eq() {
                    Version::new(current)
                } else {
                    release.version
                };
            let version_text = version.as_str().to_string();
            Release {
                version,
                order: ReleaseOrder(Vec::new()),
                major: (classifier.major_key)(&version_text),
                major_number: (classifier.major_number)(&version_text),
                kind_from_current: (classifier.classify_kind)(current, &version_text),
                beyond_declared_bound: false,
                beyond_latest_tag: false,
                needs_rust: None,
                published_at: release.published_at,
                yanked: release.yanked,
                quality: (classifier.classify_quality)(&version_text),
            }
        })
        .collect();
    releases.sort_by(|a, b| (classifier.compare)(a.version.as_str(), b.version.as_str()));
    releases.dedup_by(|a, b| a.version == b.version);
    // Two spellings of one version, such as `1.1` and `1.1.0`, are no step apart.
    let mut token = 0u32;
    let mut previous: Option<&Version> = None;
    for Release { version, order, .. } in &mut releases {
        if previous.is_some_and(|previous| {
            (classifier.compare)(previous.as_str(), version.as_str()).is_ne()
        }) {
            token = token.saturating_add(1);
        }
        *order = ReleaseOrder(token.to_be_bytes().to_vec());
        previous = Some(version);
    }
    cooldown_core::debug_assert_sorted(&releases);
    releases
}

/// Map an apply error to a resolver-conflict skip, unless it reflects a broken local environment.
///
/// A broken environment — the tool could not be spawned, a filesystem/lock fault, or a spawned tool
/// that failed because its runtime/storage is broken — stays fatal, because the adapter could not
/// reliably ask the underlying resolver for a dependency-graph decision. Only a genuine resolver
/// rejection becomes a per-candidate [`SkipReason::ResolverConflict`].
///
/// # Errors
///
/// Returns the original [`CoreError`] when it is a [local environment
/// failure](CoreError::is_local_environment_failure) rather than a resolver conflict.
pub fn skipped_on_apply_error(change: &Change, error: CoreError) -> Result<Skipped> {
    if error.is_local_environment_failure() {
        return Err(error);
    }
    Ok(Skipped {
        change: change.clone(),
        reason: SkipReason::ResolverConflict,
        offending: Some(change.package.clone()),
        detail: None,
    })
}

/// Capture one project-relative lock file as the mutation journal for a single-lock adapter.
///
/// # Errors
///
/// Returns a [`CoreError`] if the lock file state cannot be captured.
pub fn single_lock_journal(root: &Utf8Path, lockfile: &Utf8Path) -> Result<ProjectMutationJournal> {
    ProjectMutationJournal::capture(root, [lockfile])
}

/// Build a standard lock-currency verification report from a boolean probe.
#[must_use]
pub fn verify_current_report(ok: bool, ok_detail: &str, stale_detail: &str) -> LockVerifyReport {
    LockVerifyReport {
        status: if ok {
            LockStatus::Current
        } else {
            LockStatus::Stale
        },
        detail: if ok {
            ok_detail.to_string()
        } else {
            stale_detail.to_string()
        },
    }
}

/// Build a fail-closed lock-currency report for adapters that cannot prove currency yet.
#[must_use]
pub fn verify_current_unknown(lockfile: &str) -> LockVerifyReport {
    LockVerifyReport {
        status: LockStatus::Unknown,
        detail: format!(
            "{lockfile} currency cannot be verified by this adapter yet; refusing to assume it is current"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{reaching_roots, skipped_on_apply_error};
    use cooldown_core::{
        Change, CoreError, PackageId, ToolId, ToolTermination, UpdateKind, Version,
    };
    use std::collections::HashSet;

    fn change() -> Change {
        Change {
            package: PackageId::new(ToolId("mock"), "dep".to_string(), None),
            from: Version::new("1.0.0"),
            to: Version::new("2.0.0"),
            kind: UpdateKind::Minor,
            downgrade: false,
            direct: true,
            members: Vec::new(),
        }
    }

    #[test]
    fn finds_roots_that_reach_a_transitive_target() {
        // a (root) → b → d ;  c (root) → d ;  e (root) → f.  d is transitive under a and c only.
        let edges = [("a", "b"), ("b", "d"), ("c", "d"), ("e", "f")];
        let roots: HashSet<&str> = ["a", "c", "e"].into_iter().collect();

        let mut reach_d = reaching_roots(edges, &roots, "d");
        reach_d.sort_unstable();
        assert_eq!(reach_d, vec!["a", "c"]);

        // A directly-required target resolves to its single root.
        assert_eq!(reaching_roots(edges, &roots, "b"), vec!["a"]);
        // A node not in the graph yields nothing (no panic).
        assert_eq!(reaching_roots(edges, &roots, "zzz"), [] as [&str; 0]);
        // Cycles are handled (the visited set bounds the walk).
        let cyclic = [("a", "b"), ("b", "c"), ("c", "b")];
        assert_eq!(reaching_roots(cyclic, &roots, "c"), vec!["a"]);
    }

    #[test]
    fn local_tool_environment_failures_do_not_become_resolver_skips() {
        let err = CoreError::Tool {
            tool: "pnpm".into(),
            termination: ToolTermination::ExitCode(1),
            stderr: "pnpm: unable to open database file".into(),
        };

        std::assert_matches!(
            skipped_on_apply_error(&change(), err),
            Err(CoreError::Tool { .. })
        );
    }
}
