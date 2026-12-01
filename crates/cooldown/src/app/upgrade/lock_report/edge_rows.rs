//! The report rows of lock-edge rebinds, which name every source by a path-free label.
//!
//! A rebind carries complete source identities, and a private index or Git remote can hold a
//! credential anywhere in its URL: user information, path, query or fragment.
//! A row therefore shows only a label built from the parsed URL's kind and host, numbered where
//! two sources share one, and its detail is built here from the rebind's parsed parts, never
//! from text an adapter wrote.

use crate::app::{ProjectCtx, UpgradeEdgeInfo, UpgradeItem};
use cooldown_core::{EdgeReason, EdgeRebind, UpdateKind};
use std::cmp::Ordering;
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
    /// The sources the row shows.
    fn shown_sources(&self) -> Shown<&str> {
        let EdgeRebind {
            dependency,
            dependent_source,
            from_source,
            ..
        } = &self.rebind;
        Shown {
            registry: dependency.registry.as_deref(),
            dependent_source: dependent_source.as_deref(),
            from_source: from_source.as_deref(),
        }
    }

    /// The policy's reason in the report's words.
    fn reason_text(&self) -> Option<String> {
        let EdgeRebind {
            reason, dependency, ..
        } = &self.rebind;
        reason
            .as_ref()
            .map(|reason| reason_text(reason, &dependency.name))
    }

    /// The report row for the rebind, every field but its source labels and detail filled in:
    /// the package column names the dependency whose binding moved, From/To carry the binding
    /// versions, and the `edge` block names the dependent and the policy outcome.
    /// Version summary counts exclude edge rows explicitly.
    fn unlabelled_item(&self) -> UpgradeItem {
        let EdgeRow { pctx, kind, rebind } = self;
        UpgradeItem {
            name: rebind.dependency.name.clone(),
            tool: pctx.tool.as_str().to_string(),
            project: pctx.rel_path.to_string(),
            direct: false,
            downgrade: false,
            members: Vec::new(),
            registry: None,
            from: rebind.from.to_string(),
            to: rebind.to.to_string(),
            kind: *kind,
            applied: rebind.action.is_applied(),
            skipped: None,
            error: None,
            edge: Some(UpgradeEdgeInfo {
                dependent: rebind.dependent.clone(),
                dependent_version: rebind.dependent_version.to_string(),
                dependent_source: None,
                action: rebind.action,
                detail: None,
            }),
            security: None,
        }
    }
}

/// The sources one edge row shows, or a value derived from each of them.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Shown<T> {
    registry: Option<T>,
    dependent_source: Option<T>,
    from_source: Option<T>,
}

impl<T> Shown<T> {
    /// Derives a value from each source, or returns `None` when `derive` does for one.
    fn try_map<U>(self, mut derive: impl FnMut(T) -> Option<U>) -> Option<Shown<U>> {
        let mut field = |source: Option<T>| match source {
            Some(source) => derive(source).map(Some),
            None => Some(None),
        };
        Some(Shown {
            registry: field(self.registry)?,
            dependent_source: field(self.dependent_source)?,
            from_source: field(self.from_source)?,
        })
    }

    /// The sources that are present.
    fn present(self) -> impl Iterator<Item = T> {
        [self.registry, self.dependent_source, self.from_source]
            .into_iter()
            .flatten()
    }
}

/// The report rows of `rows`, or `None` when a row shows a source no label was built for.
///
/// Sources that share a label are numbered in the order they first appear over the rows as the
/// report lists them ([`report_order`](super::super::report_order)), and rows that order leaves
/// tied are ordered by the rest of what they show: dependent, binding target, action, the
/// unnumbered labels of their sources, and reason.
/// Only rows alike in all of that are ordered at random for each run, since an order derived from
/// their sources, such as the audit's, would let a number tell how two secrets compare.
pub(super) fn edge_items(rows: Vec<EdgeRow<'_>>) -> Option<Vec<UpgradeItem>> {
    let ties = std::collections::hash_map::RandomState::new();
    let mut drafts: Vec<Draft<'_>> = rows
        .into_iter()
        .enumerate()
        .map(|(index, row)| Draft {
            item: row.unlabelled_item(),
            tie: ties.hash_one(index),
            row,
        })
        .collect();
    drafts.sort_by(Draft::cmp_shown);
    let labels = SourceLabels::new(
        drafts
            .iter()
            .flat_map(|draft| draft.row.shown_sources().present()),
    );
    drafts
        .into_iter()
        .map(|draft| draft.labelled(&labels))
        .collect()
}

/// A row's report item before its sources are labelled, and the random rank that orders it among
/// rows alike in everything they show.
struct Draft<'a> {
    item: UpgradeItem,
    tie: u64,
    row: EdgeRow<'a>,
}

impl Draft<'_> {
    /// The order of two rows by what they show, then by their random rank.
    fn cmp_shown(left: &Self, right: &Self) -> Ordering {
        let hosts = |draft: &Self| {
            draft
                .row
                .shown_sources()
                .try_map(|source| Some(host_label(source)))
        };
        let (left_edge, right_edge) = (&left.row.rebind, &right.row.rebind);
        super::super::report_order(&left.item, &right.item)
            .then_with(|| left_edge.dependent.cmp(&right_edge.dependent))
            .then_with(|| {
                left_edge
                    .dependent_version
                    .as_str()
                    .cmp(right_edge.dependent_version.as_str())
            })
            .then_with(|| left_edge.to.as_str().cmp(right_edge.to.as_str()))
            .then_with(|| {
                left_edge
                    .action
                    .wire_value()
                    .cmp(right_edge.action.wire_value())
            })
            .then_with(|| hosts(left).cmp(&hosts(right)))
            .then_with(|| left.row.reason_text().cmp(&right.row.reason_text()))
            .then(left.tie.cmp(&right.tie))
    }

    /// The finished report item, or `None` when one of its sources has no label.
    fn labelled(self, labels: &SourceLabels) -> Option<UpgradeItem> {
        let Draft { mut item, row, .. } = self;
        let shown = labels.of(row.shown_sources())?;
        let detail = edge_detail(&row, &shown);
        item.registry.clone_from(&shown.registry);
        if let Some(edge) = &mut item.edge {
            edge.dependent_source = shown.dependent_source;
            edge.detail = detail;
        }
        Some(item)
    }
}

/// The detail of an edge row: the policy's reason, then, unless the edge stayed within crates.io,
/// the two blocks it moved between as their lock entries, each source spelled as its label.
fn edge_detail(row: &EdgeRow<'_>, shown: &Shown<String>) -> Option<String> {
    let rebind = &row.rebind;
    let name = &rebind.dependency.name;
    let block = |version: &cooldown_core::Version, label: Option<&str>| match label {
        Some(label) => format!("{name} {version} ({label})"),
        None => format!("{name} {version}"),
    };
    let crates_io = Some(CRATES_IO_SOURCE);
    let within_crates_io = rebind.from_source.as_deref() == crates_io
        && rebind.dependency.registry.as_deref() == crates_io;
    let moved = (!within_crates_io).then(|| {
        format!(
            r#"the binding target changed: "{}" → "{}""#,
            block(&rebind.from, shown.from_source.as_deref()),
            block(&rebind.to, shown.registry.as_deref())
        )
    });
    match (row.reason_text(), moved) {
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

    /// The labels of `sources`, or `None` when the labels were not built from one of them.
    fn of(&self, sources: Shown<&str>) -> Option<Shown<String>> {
        sources.try_map(|source| self.labels.get(source).cloned())
    }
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
        rebind_of(dependent, "uuid", registry)
    }

    /// A rebound edge of `dependent` to `dependency` in `registry`, which it was already bound in.
    fn rebind_of(dependent: &str, dependency: &str, registry: &str) -> EdgeRebind {
        EdgeRebind {
            dependent: dependent.to_string(),
            dependent_version: Version::new("1.0.0"),
            dependent_source: Some(CRATES_IO_SOURCE.to_string()),
            dependency: PackageId::new(CARGO, dependency, Some(registry.to_string())),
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

    /// Sources are numbered in the order the report lists its rows, by dependency name before
    /// dependent, so `#1` shows before `#2` whichever source holds the smaller secret.
    #[test]
    fn ordinals_follow_the_listed_order() -> eyre::Result<()> {
        let low = "sparse+https://host.example/AAA-TOKEN/index/";
        let high = "sparse+https://host.example/ZZZ-TOKEN/index/";
        for [z_source, a_source] in [[low, high], [high, low]] {
            let items = items(vec![
                rebind_of("alpha", "z_dep", z_source),
                rebind_of("beta", "a_dep", a_source),
            ])?;

            let listed: Vec<_> = items
                .iter()
                .map(|item| (item.name.as_str(), item.registry.as_deref()))
                .collect();
            assert_eq!(
                listed,
                [
                    ("a_dep", Some("sparse:host.example#1")),
                    ("z_dep", Some("sparse:host.example#2")),
                ]
            );
        }
        Ok(())
    }

    /// Rows that differ only in their sources' unnumbered labels are listed by those labels, in
    /// whatever order the audit gave them, so no random rank decides their order.
    #[test]
    fn rows_apart_in_their_labels_are_listed_by_them() -> eyre::Result<()> {
        let first = rebind("twin", "sparse+https://a.example/Z-TOKEN/index/");
        let second = rebind("twin", "sparse+https://b.example/A-TOKEN/index/");
        for rebinds in [
            vec![first.clone(), second.clone()],
            vec![second.clone(), first.clone()],
        ] {
            let registries: Vec<_> = items(rebinds)?
                .into_iter()
                .filter_map(|item| item.registry)
                .collect();

            assert_eq!(registries, ["sparse:a.example", "sparse:b.example"]);
        }
        Ok(())
    }

    /// Two rows alike in everything they show still name their two indexes apart, and crates.io
    /// keeps its name beside them; only their order is left to chance.
    #[test]
    fn rows_alike_in_all_they_show_name_their_sources_apart() -> eyre::Result<()> {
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

    /// A move between two versions within one private index names that index by its label, as
    /// a move to another source does.
    #[test]
    fn a_move_within_a_private_index_names_it() -> eyre::Result<()> {
        let items = items(vec![EdgeRebind {
            to: Version::new("2.0.0"),
            ..rebind("app", "sparse+https://index.example/TOKEN/index/")
        }])?;
        let details: Vec<_> = items
            .iter()
            .filter_map(|item| item.edge.as_ref()?.detail.as_deref())
            .collect();

        assert_eq!(
            details,
            [
                r#"the binding target changed: "uuid 1.0.0 (sparse:index.example)" → "uuid 2.0.0 (sparse:index.example)""#
            ]
        );
        Ok(())
    }

    /// A row whose source the labels were not built from gets no label at all, rather than an
    /// unnumbered one that could match another source's.
    #[test]
    fn a_source_outside_the_labels_has_no_label() {
        let pctx = project_ctx(CARGO, ".");
        let row = |registry: &str| EdgeRow {
            pctx: &pctx,
            kind: UpdateKind::Minor,
            rebind: rebind("app", registry),
        };
        let shown = "sparse+https://host.example/A-TOKEN/index/";
        let labels = SourceLabels::new([shown, CRATES_IO_SOURCE]);

        assert!(labels.of(row(shown).shown_sources()).is_some());
        let unlabelled = row("sparse+https://host.example/B-TOKEN/index/");
        assert!(labels.of(unlabelled.shown_sources()).is_none());
    }
}
