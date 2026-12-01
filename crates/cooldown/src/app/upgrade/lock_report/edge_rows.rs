//! The report rows of lock-edge rebinds, which name every source by a path-free label.
//!
//! A rebind carries complete source identities, and a private index or Git remote can hold a
//! credential anywhere in its URL: user information, path, query or fragment.
//! A row therefore shows only a label built from the parsed URL's kind and host, numbered where
//! two sources share one, and its detail is built here from the rebind's parsed parts, never
//! from text an adapter wrote.

use crate::app::{ProjectCtx, UpgradeEdgeInfo, UpgradeItem};
use cooldown_core::{EdgeReason, EdgeRebind, UpdateKind};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::BuildHasher as _;

/// The crates.io index as a Cargo lock spells its source.
const CRATES_IO_SOURCE: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// One lock-edge rebind in `pctx`'s project that the report shows, before its sources are
/// labelled.
pub(super) struct EdgeRow<'a> {
    pub(super) pctx: &'a ProjectCtx,
    pub(super) kind: UpdateKind,
    pub(super) rebind: EdgeRebind,
}

impl EdgeRow<'_> {
    /// Every source the row shows: its dependency's, its dependent's and its prior binding's.
    fn shown_sources(&self) -> impl Iterator<Item = &str> {
        let EdgeRebind {
            dependency,
            dependent_source,
            from_source,
            ..
        } = &self.rebind;
        [
            dependency.registry.as_deref(),
            dependent_source.as_deref(),
            from_source.as_deref(),
        ]
        .into_iter()
        .flatten()
    }

    /// The order of `self` and `other` by the fields a row shows in the clear, none of which
    /// derives from a source.
    fn cmp_shown(&self, other: &Self) -> std::cmp::Ordering {
        let (left, right) = (&self.rebind, &other.rebind);
        self.pctx
            .rel_path
            .cmp(&other.pctx.rel_path)
            .then_with(|| left.dependent.cmp(&right.dependent))
            .then_with(|| {
                left.dependent_version
                    .as_str()
                    .cmp(right.dependent_version.as_str())
            })
            .then_with(|| left.dependency.name.cmp(&right.dependency.name))
            .then_with(|| left.from.as_str().cmp(right.from.as_str()))
            .then_with(|| left.to.as_str().cmp(right.to.as_str()))
            .then_with(|| left.action.wire_value().cmp(right.action.wire_value()))
    }
}

/// The report rows of `rows`, or `None` when a row shows a source no label was built for.
///
/// Sources that share a label are numbered in the order they first appear over the rows sorted
/// by the fields they show in the clear ([`EdgeRow::cmp_shown`]).
/// Rows equal in all of those are ordered at random for each run, since any order derived from
/// their sources, such as the audit's, would let a number tell how two secrets compare.
pub(super) fn edge_items(rows: Vec<EdgeRow<'_>>) -> Option<Vec<UpgradeItem>> {
    let ties = std::collections::hash_map::RandomState::new();
    let mut ranked: Vec<RankedRow<'_>> = rows
        .into_iter()
        .enumerate()
        .map(|(index, row)| RankedRow {
            tie: ties.hash_one(index),
            row,
        })
        .collect();
    ranked.sort_by(|left, right| {
        left.row
            .cmp_shown(&right.row)
            .then(left.tie.cmp(&right.tie))
    });
    let labels = SourceLabels::new(ranked.iter().flat_map(|ranked| ranked.row.shown_sources()));
    ranked
        .iter()
        .map(|ranked| edge_item(&ranked.row, &labels))
        .collect()
}

/// A row and the random rank that orders it among rows equal in every field shown in the clear.
struct RankedRow<'a> {
    tie: u64,
    row: EdgeRow<'a>,
}

/// The report row for one lock-edge rebind: the package column names the dependency whose binding
/// moved, From/To carry the binding versions, and the `edge` block names the dependent and the
/// policy outcome.
/// Version summary counts exclude edge rows explicitly.
fn edge_item(row: &EdgeRow<'_>, labels: &SourceLabels) -> Option<UpgradeItem> {
    let EdgeRow { pctx, kind, rebind } = row;
    let shown = labels.of(rebind)?;
    let detail = edge_detail(rebind, &shown);
    Some(UpgradeItem {
        name: rebind.dependency.name.clone(),
        tool: pctx.tool.as_str().to_string(),
        project: pctx.rel_path.to_string(),
        direct: false,
        downgrade: false,
        members: Vec::new(),
        registry: shown.registry,
        from: rebind.from.to_string(),
        to: rebind.to.to_string(),
        kind: *kind,
        applied: rebind.action.is_applied(),
        skipped: None,
        error: None,
        edge: Some(UpgradeEdgeInfo {
            dependent: rebind.dependent.clone(),
            dependent_version: rebind.dependent_version.to_string(),
            dependent_source: shown.dependent_source,
            action: rebind.action,
            detail,
        }),
        security: None,
    })
}

/// The detail of an edge row: the policy's reason, then, when the edge moved to another source,
/// the two blocks it moved between as their lock entries, each source spelled as its label.
fn edge_detail(rebind: &EdgeRebind, shown: &ShownLabels) -> Option<String> {
    let name = &rebind.dependency.name;
    let reason = rebind
        .reason
        .as_ref()
        .map(|reason| reason_text(reason, name));
    let block = |version: &cooldown_core::Version, label: Option<&str>| match label {
        Some(label) => format!("{name} {version} ({label})"),
        None => format!("{name} {version}"),
    };
    let moved = (rebind.from_source != rebind.dependency.registry).then(|| {
        format!(
            r#"the binding target changed: "{}" → "{}""#,
            block(&rebind.from, shown.from_source.as_deref()),
            block(&rebind.to, shown.registry.as_deref())
        )
    });
    match (reason, moved) {
        (Some(reason), Some(moved)) => Some(format!("{reason}; {moved}")),
        (reason, moved) => reason.or(moved),
    }
}

/// The report's wording of `reason`, for an edge to `dependency`.
fn reason_text(reason: &EdgeReason, dependency: &str) -> String {
    match reason {
        EdgeReason::SourceSuffixedEntry => {
            "the dependency entry carries a source suffix, so its requirement cannot be \
             identified safely"
                .to_string()
        }
        EdgeReason::SharedEntryName => {
            "several version-qualified entries share the dependency name, so their requirements \
             cannot be identified safely"
                .to_string()
        }
        EdgeReason::OutsideCratesIo => {
            "the edge resolves outside crates.io, which the edge policy does not correct"
                .to_string()
        }
        EdgeReason::RequirementUnidentified => {
            "cargo metadata did not identify the dependent's requirement for this lock edge"
                .to_string()
        }
        EdgeReason::MetadataUnavailable => {
            "cargo metadata was unavailable to identify the dependent's requirement for this \
             lock edge"
                .to_string()
        }
        EdgeReason::WouldOrphan { version } => {
            format!(
                "rebinding away from {dependency} {version} would orphan its last lock reference"
            )
        }
        EdgeReason::TextMismatch => {
            "the lock text did not match the parsed entry; correction skipped".to_string()
        }
        EdgeReason::VerificationFailed => {
            "the corrected lock failed cargo's --locked verification; kept the resolver's binding"
                .to_string()
        }
        EdgeReason::IsolationBudgetExhausted => {
            "the correction isolation budget was exhausted before cargo could validate this edge"
                .to_string()
        }
    }
}

/// The labels of the sources one report's edge rows show.
///
/// Each source is labelled by its [`host_label`].
/// Distinct sources that share one, such as two indexes on one host, are numbered in the order
/// they first appear, as `sparse:host#1` and `sparse:host#2`.
struct SourceLabels {
    labels: BTreeMap<String, String>,
}

impl SourceLabels {
    /// Labels `sources`, every source the report shows, in the order the report shows them.
    fn new<'a>(sources: impl IntoIterator<Item = &'a str>) -> Self {
        let mut seen = BTreeSet::new();
        let mut by_label: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for source in sources.into_iter().filter(|source| seen.insert(*source)) {
            by_label.entry(host_label(source)).or_default().push(source);
        }
        let mut labels = BTreeMap::new();
        for (label, sources) in by_label {
            let shared = sources.len() > 1;
            for (ordinal, source) in (1_usize..).zip(sources) {
                let label = if shared {
                    format!("{label}#{ordinal}")
                } else {
                    label.clone()
                };
                labels.insert(source.to_string(), label);
            }
        }
        SourceLabels { labels }
    }

    /// The labels of the sources `rebind` shows, or `None` when the labels were not built from
    /// one of them.
    fn of(&self, rebind: &EdgeRebind) -> Option<ShownLabels> {
        let label = |source: Option<&str>| match source {
            Some(source) => self.labels.get(source).cloned().map(Some),
            None => Some(None),
        };
        Some(ShownLabels {
            registry: label(rebind.dependency.registry.as_deref())?,
            dependent_source: label(rebind.dependent_source.as_deref())?,
            from_source: label(rebind.from_source.as_deref())?,
        })
    }
}

/// The labels of the sources one edge row shows, each absent where its source is.
struct ShownLabels {
    registry: Option<String>,
    dependent_source: Option<String>,
    from_source: Option<String>,
}

/// Returns the path-free label of a lock source: `crates.io` for the crates.io index, and
/// otherwise its kind and host, such as `sparse:index.example.com` or `git:github.com`, or
/// `git:local` for a `file:` URL.
///
/// It is read from the parsed URL's host and port alone, so nothing a source carries in its user
/// information, path, query or fragment reaches it.
/// A source that does not parse is labelled by its kind alone, or as `source`.
fn host_label(source: &str) -> String {
    if source == CRATES_IO_SOURCE {
        return "crates.io".to_string();
    }
    // The kind is whatever precedes the first `+`, which a malformed source could place inside
    // its URL, so only a plain word is trusted to be one.
    let Some((kind, address)) = source.split_once('+').filter(|(kind, _)| {
        !kind.is_empty()
            && kind
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '-')
    }) else {
        return "source".to_string();
    };
    let Ok(url) = url::Url::parse(address) else {
        return kind.to_string();
    };
    if url.scheme() == "file" {
        return format!("{kind}:local");
    }
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{kind}:{host}:{port}"),
        (Some(host), None) => format!("{kind}:{host}"),
        (None, _) => kind.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{CRATES_IO_SOURCE, EdgeRow, SourceLabels, edge_items, host_label};
    use crate::app::UpgradeItem;
    use crate::app::workspace::tests::project_ctx;
    use color_eyre::eyre::{self, OptionExt as _};
    use cooldown_core::{
        EdgeBindingAction, EdgeReason, EdgeRebind, PackageId, ToolId, UpdateKind, Version,
    };

    const CARGO: ToolId = ToolId("cargo");

    /// A rebound edge of `dependent` to `uuid` in `registry`, which it was already bound in.
    fn rebind(dependent: &str, registry: &str) -> EdgeRebind {
        EdgeRebind {
            dependent: dependent.to_string(),
            dependent_version: Version::new("1.0.0"),
            dependent_source: Some(CRATES_IO_SOURCE.to_string()),
            dependency: PackageId::new(CARGO, "uuid", Some(registry.to_string())),
            from: Version::new("1.0.0"),
            from_source: Some(registry.to_string()),
            to: Version::new("1.1.0"),
            action: EdgeBindingAction::Rebound,
            reason: None,
        }
    }

    /// The report rows of `rebinds`, all in one project.
    fn items(rebinds: Vec<EdgeRebind>) -> eyre::Result<Vec<UpgradeItem>> {
        let pctx = project_ctx(CARGO, ".");
        let rows = rebinds
            .into_iter()
            .map(|rebind| EdgeRow {
                pctx: &pctx,
                kind: UpdateKind::Minor,
                rebind,
            })
            .collect();
        edge_items(rows).ok_or_eyre("every shown source has a label")
    }

    /// The registry label of the row whose dependent is `dependent`.
    fn registry_of<'a>(items: &'a [UpgradeItem], dependent: &str) -> Option<&'a str> {
        items
            .iter()
            .find(|item| {
                item.edge
                    .as_ref()
                    .is_some_and(|edge| edge.dependent == dependent)
            })
            .and_then(|item| item.registry.as_deref())
    }

    /// A host label keeps the kind and host of every source shape a Cargo lock records, and
    /// nothing a credential could ride in: user information, a path segment, a query or a
    /// fragment.
    #[test]
    fn host_labels_carry_no_path_or_credential() {
        assert_eq!(host_label(CRATES_IO_SOURCE), "crates.io");

        // Registries whose path holds a token
        assert_eq!(
            host_label("sparse+https://host.example/TOKEN/index/"),
            "sparse:host.example"
        );
        assert_eq!(
            host_label("registry+https://user:secret@host.example:8443/TOKEN/index"),
            "registry:host.example:8443"
        );
        // A bracketed IPv6 host closes with `]`, which must not end the parse early.
        assert_eq!(
            host_label("sparse+https://[fd00::1]/TOKEN/index/"),
            "sparse:[fd00::1]"
        );

        // Git remotes, local and remote
        assert_eq!(
            host_label("git+https://host.example/TOKEN/repo.git?branch=main#0123abcd"),
            "git:host.example"
        );
        assert_eq!(
            host_label("git+ssh://git@host.example/org/repo"),
            "git:host.example"
        );
        assert_eq!(host_label("git+file:///home/user/TOKEN/repo"), "git:local");

        // Shapes that do not parse fall back to the kind, or to no name at all.
        assert_eq!(host_label("sparse+not a url TOKEN"), "sparse");
        assert_eq!(host_label("https://user:TO+KEN@host.example/"), "source");
        assert_eq!(host_label("proxy.example"), "source");
    }

    /// Which row's source is `#1` follows the fields the rows show in the clear, so swapping which
    /// source holds the lexically smaller secret path leaves every row's number where it was.
    #[test]
    fn ordinals_follow_the_rows_not_the_secrets() -> eyre::Result<()> {
        let low = "sparse+https://host.example/AAA-TOKEN/index/";
        let high = "sparse+https://host.example/ZZZ-TOKEN/index/";
        for [alpha_source, beta_source] in [[low, high], [high, low]] {
            // The rows arrive in neither order, so the input order decides nothing either.
            let items = items(vec![
                rebind("beta", beta_source),
                rebind("alpha", alpha_source),
            ])?;

            assert_eq!(registry_of(&items, "alpha"), Some("sparse:host.example#1"));
            assert_eq!(registry_of(&items, "beta"), Some("sparse:host.example#2"));
        }
        Ok(())
    }

    /// Two rows equal in every field shown in the clear still name their two indexes apart, and
    /// crates.io keeps its name beside them.
    #[test]
    fn rows_equal_in_the_clear_name_their_sources_apart() -> eyre::Result<()> {
        let items = items(vec![
            rebind("serde_json", "registry+https://twins.example/A-TOKEN/index"),
            rebind("serde_json", "registry+https://twins.example/B-TOKEN/index"),
        ])?;

        let mut registries: Vec<_> = items
            .iter()
            .filter_map(|item| item.registry.as_deref())
            .collect();
        registries.sort_unstable();
        assert_eq!(
            registries,
            ["registry:twins.example#1", "registry:twins.example#2"]
        );
        let dependent_sources: Vec<_> = items
            .iter()
            .filter_map(|item| item.edge.as_ref()?.dependent_source.as_deref())
            .collect();
        assert_eq!(dependent_sources, ["crates.io", "crates.io"]);
        Ok(())
    }

    /// The detail names the policy's reason in the report's own words, then the move between two
    /// sources by their labels, so nothing an adapter wrote and no source path reaches it.
    #[test]
    fn details_spell_reasons_and_source_moves_from_parsed_parts() -> eyre::Result<()> {
        let git = "git+https://user:SECRET@git.example/TOKEN/repo.git?branch=main#0123abcd";
        let moved = EdgeRebind {
            from: Version::new("1.0.0"),
            from_source: Some("sparse+https://[fd00::1]/TOKEN/index/".to_string()),
            to: Version::new("2.0.0"),
            action: EdgeBindingAction::Unaddressable,
            reason: Some(EdgeReason::OutsideCratesIo),
            ..rebind("app", git)
        };
        let held = EdgeRebind {
            action: EdgeBindingAction::Held,
            reason: Some(EdgeReason::WouldOrphan {
                version: Version::new("1.0.0"),
            }),
            ..rebind("lib", CRATES_IO_SOURCE)
        };

        let items = items(vec![moved, held])?;
        let details: Vec<_> = items
            .iter()
            .filter_map(|item| item.edge.as_ref()?.detail.as_deref())
            .collect();

        assert_eq!(
            details,
            [
                r#"the edge resolves outside crates.io, which the edge policy does not correct; the binding target changed: "uuid 1.0.0 (sparse:[fd00::1])" → "uuid 2.0.0 (git:git.example)""#,
                "rebinding away from uuid 1.0.0 would orphan its last lock reference",
            ]
        );
        Ok(())
    }

    /// A row whose source the labels were not built from gets no label at all, rather than an
    /// unnumbered one that could match another source's.
    #[test]
    fn a_source_outside_the_labels_has_no_label() {
        let shown = "sparse+https://host.example/A-TOKEN/index/";
        let labels = SourceLabels::new([shown, CRATES_IO_SOURCE]);

        assert!(labels.of(&rebind("app", shown)).is_some());
        assert!(
            labels
                .of(&rebind("app", "sparse+https://host.example/B-TOKEN/index/"))
                .is_none()
        );
    }
}
