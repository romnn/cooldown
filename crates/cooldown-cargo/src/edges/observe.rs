//! The observation diff: which edge bindings moved between two locks, computed over the raw
//! per-block qualified-entry multisets so that moves among entries too ambiguous to *rewrite*
//! (renamed multi-version deps and source-suffixed entries) are still reported.

use super::{BindingChange, LockEdgeView, LockPackageId};

/// The elements of `left` minus `right` as multisets.
pub(crate) fn multiset_difference<T: PartialEq + Clone>(left: &[T], right: &[T]) -> Vec<T> {
    let mut remaining: Vec<&T> = right.iter().collect();
    left.iter()
        .filter(
            |version| match remaining.iter().position(|candidate| candidate == version) {
                Some(index) => {
                    remaining.swap_remove(index);
                    false
                }
                None => true,
            },
        )
        .cloned()
        .collect()
}

/// Whether every way of matching a dependent's `before` entries of one name with its `after`
/// entries moves `vacated` onto `adopted` alike.
///
/// The lock does not say which entry belongs to which declaration, so a dependent holding one
/// name through several renamed entries could have moved them in more than one way: entries
/// `x`, `y` becoming `y`, `z` are either `x → y` beside `y → z`, or `x → z` beside an unmoved
/// `y`.
/// The matchings agree only when the departing entries share one spelling, the arriving entries
/// share another, as many arrive as depart, and every entry that stayed is one of the two.
fn forced_pairing(before: &[String], vacated: &[String], adopted: &[String]) -> bool {
    let (Some(from), Some(to)) = (vacated.first(), adopted.first()) else {
        return false;
    };
    vacated.len() == adopted.len()
        && vacated.iter().all(|entry| entry == from)
        && adopted.iter().all(|entry| entry == to)
        && multiset_difference(before, vacated)
            .iter()
            .all(|kept| kept == from || kept == to)
}

/// A dependent both locks hold whose entries of one name moved in a way no single matching of
/// its entries pairs ([`forced_pairing`]), so [`binding_changes`] claims no rebind for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnforcedChange {
    pub(crate) dependent: LockPackageId,
    pub(crate) dependency: String,
    /// The block each of the dependent's entries binds in the earlier lock, `None` where the lock
    /// names no single block for it.
    pub(crate) before: Vec<Option<LockPackageId>>,
    /// The block each of its entries binds in the later lock, likewise.
    pub(crate) after: Vec<Option<LockPackageId>>,
}

impl UnforcedChange {
    /// Whether every block the entries that left bound stays in `after`, and every block the
    /// entries that arrived bind was already in `before`: then no matching of the entries moves
    /// a version, only bindings among blocks both locks hold.
    pub(crate) fn coexists(&self, before: &LockEdgeView, after: &LockEdgeView) -> bool {
        let stays = |targets: &[Option<LockPackageId>], view: &LockEdgeView| {
            targets.iter().all(|target| {
                target
                    .as_ref()
                    .is_some_and(|target| view.contains_package(target))
            })
        };
        stays(&multiset_difference(&self.before, &self.after), after)
            && stays(&multiset_difference(&self.after, &self.before), before)
    }
}

/// Every dependent both locks hold whose entries of one name moved in a way no single matching
/// of its entries pairs.
pub(crate) fn unforced_changes(before: &LockEdgeView, after: &LockEdgeView) -> Vec<UnforcedChange> {
    let mut changes = Vec::new();
    for ((dependent, dependency), after_entries) in &after.qualified {
        let Some(before_entries) = before
            .qualified
            .get(&(dependent.clone(), dependency.clone()))
        else {
            continue;
        };
        let vacated = multiset_difference(before_entries, after_entries);
        let adopted = multiset_difference(after_entries, before_entries);
        if vacated.is_empty()
            || adopted.is_empty()
            || forced_pairing(before_entries, &vacated, &adopted)
        {
            continue;
        }
        let targets = |view: &LockEdgeView, entries: &[String]| -> Vec<Option<LockPackageId>> {
            entries
                .iter()
                .map(|entry| view.dependency_target(dependency, entry))
                .collect()
        };
        let change = UnforcedChange {
            dependent: dependent.clone(),
            dependency: dependency.clone(),
            before: targets(before, before_entries),
            after: targets(after, after_entries),
        };
        // An entry respelled with its source, as Cargo does once another source has the same
        // version, binds the same block, so only the text changed.
        // That holds only when every entry that changed resolves: two unresolved entries compare
        // equal whichever blocks they bind, while an entry that stayed is no evidence either way.
        let left = targets(before, &vacated);
        let arrived = targets(after, &adopted);
        if left.iter().chain(&arrived).all(Option::is_some)
            && multiset_difference(&left, &arrived).is_empty()
            && multiset_difference(&arrived, &left).is_empty()
        {
            continue;
        }
        changes.push(change);
    }
    changes
}

/// Bindings that moved between `before` and `after` for `[[package]]` blocks present in both locks
/// under the same `(name, version, source)` identity.
///
/// The comparison uses per-block qualified-entry multisets verbatim, including source suffixes.
/// It therefore observes rebinds among entries too ambiguous to rewrite and keeps twin blocks with
/// the same `(name, version)` identity independent.
/// Vacated and adopted entries pair only where every matching of the dependent's entries pairs
/// them alike ([`forced_pairing`]); otherwise the lock cannot say which entry moved where, and
/// no rebind is claimed.
/// A pair whose entries differ only in source is reported with the source move in `detail`.
///
/// Changed block identities, unpaired entries, and endpoints absent from either lock are not
/// rebinds.
/// Those cases describe a legitimately re-resolved dependent or an edge following a slot-level
/// version change already represented by an applied row.
/// A genuine rebinding moves between versions that coexist throughout.
pub(crate) fn binding_changes(before: &LockEdgeView, after: &LockEdgeView) -> Vec<BindingChange> {
    let mut changes = Vec::new();
    for ((block, dependency), after_entries) in &after.qualified {
        let key = (block.clone(), dependency.clone());
        let Some(before_entries) = before.qualified.get(&key) else {
            continue;
        };
        if before_entries == after_entries {
            continue;
        }
        let vacated = multiset_difference(before_entries, after_entries);
        let adopted = multiset_difference(after_entries, before_entries);
        if !forced_pairing(before_entries, &vacated, &adopted) {
            continue;
        }
        for (from_entry, to_entry) in vacated.into_iter().zip(adopted) {
            let Some(from) = before.dependency_target(dependency, &from_entry) else {
                continue;
            };
            let Some(to) = after.dependency_target(dependency, &to_entry) else {
                continue;
            };
            if !after.contains_package(&from) || !before.contains_package(&to) {
                continue;
            }
            let crates_io_move = from.source() == Some(crate::cargocmd::CRATES_IO_SOURCE)
                && to.source() == Some(crate::cargocmd::CRATES_IO_SOURCE);
            let detail = (!crates_io_move).then(|| {
                let from_entry = cooldown_core::redact::url_secrets(&from_entry);
                let to_entry = cooldown_core::redact::url_secrets(&to_entry);
                format!("the binding target changed: \"{from_entry}\" → \"{to_entry}\"")
            });
            changes.push(BindingChange {
                dependent: block.clone(),
                dependency: dependency.clone(),
                before: from,
                after: to,
                detail,
            });
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::super::tests::{CHURNED_LOCK, key, view};
    use super::*;
    use indoc::formatdoc;

    fn target(version: &str, source: &str) -> super::super::LockPackageId {
        super::super::LockPackageId::new("uuid", version, Some(source))
    }

    fn dep_target(version: &str) -> super::super::LockPackageId {
        super::super::LockPackageId::new("dep", version, Some(crate::cargocmd::CRATES_IO_SOURCE))
    }

    #[test]
    fn binding_changes_report_moves_and_skip_changed_dependents() {
        let before = view(CHURNED_LOCK);
        let after_text = CHURNED_LOCK.replace(
            "checksum = \"aa\"\ndependencies = [\n \"itoa\",\n \"uuid 0.8.2\",",
            "checksum = \"aa\"\ndependencies = [\n \"itoa\",\n \"uuid 1.24.0\",",
        );
        assert_ne!(after_text, CHURNED_LOCK, "the fixture edit must apply");
        let after = view(&after_text);
        let changes = binding_changes(&before, &after);
        assert_eq!(
            changes,
            vec![BindingChange {
                dependent: key("diesel", "2.3.11"),
                dependency: "uuid".to_string(),
                before: target("0.8.2", crate::cargocmd::CRATES_IO_SOURCE),
                after: target("1.24.0", crate::cargocmd::CRATES_IO_SOURCE),
                detail: None,
            }]
        );

        // A dependent whose own version changed is not compared: its list was re-resolved.
        let moved_dependent = after_text.replace(
            "name = \"diesel\"\nversion = \"2.3.11\"",
            "name = \"diesel\"\nversion = \"2.3.12\"",
        );
        let after_moved = view(&moved_dependent);
        assert_eq!(binding_changes(&before, &after_moved), []);
    }

    /// The observation diff must also see edges the policies cannot rewrite: `app` holds `uuid`
    /// through TWO renamed entries (an ambiguous pair with no `binding`), yet a move of one of them
    /// still surfaces via the qualified-entry multisets.
    #[test]
    fn binding_changes_observe_an_ambiguous_multi_entry_move() {
        let before = view(CHURNED_LOCK);
        let after_text = CHURNED_LOCK.replace(
            " \"uuid 0.8.2\",\n \"uuid 1.24.0\",\n]",
            " \"uuid 0.8.2\",\n \"uuid 0.8.2\",\n]",
        );
        assert_ne!(after_text, CHURNED_LOCK, "the fixture edit must apply");
        let after = view(&after_text);

        let changes = binding_changes(&before, &after);
        assert_eq!(
            changes,
            vec![BindingChange {
                dependent: super::super::tests::path_key("app", "0.1.0"),
                dependency: "uuid".to_string(),
                before: target("1.24.0", crate::cargocmd::CRATES_IO_SOURCE),
                after: target("0.8.2", crate::cargocmd::CRATES_IO_SOURCE),
                detail: None,
            }],
            "an ambiguous pair's move must still be observed"
        );
        // The pair remains untouchable for rewrites all the same.
        assert_eq!(after.binding(&key("app", "0.1.0"), "uuid"), None);
    }

    /// Renamed entries `0.8.2`, `1.24.0` becoming `1.24.0`, `1.25.0` moved either `0.8.2 → 1.24.0`
    /// beside `1.24.0 → 1.25.0`, or `0.8.2 → 1.25.0` beside an unmoved `1.24.0`; the lock cannot
    /// tell which, so no rebind is claimed rather than one the matching invents.
    #[test]
    fn binding_changes_claim_no_move_an_entry_matching_cannot_decide() {
        let lock = |app: &str| {
            formatdoc! {r#"
                version = 4

                [[package]]
                name = "app"
                version = "0.1.0"
                dependencies = [{app}]

                [[package]]
                name = "holder"
                version = "1.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
                dependencies = [
                 "uuid 0.8.2",
                 "uuid 1.24.0",
                 "uuid 1.25.0",
                ]

                [[package]]
                name = "uuid"
                version = "0.8.2"
                source = "registry+https://github.com/rust-lang/crates.io-index"

                [[package]]
                name = "uuid"
                version = "1.24.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"

                [[package]]
                name = "uuid"
                version = "1.25.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#}
        };
        let before = lock(r#""uuid 0.8.2", "uuid 1.24.0""#);
        let after = lock(r#""uuid 1.24.0", "uuid 1.25.0""#);

        assert_eq!(binding_changes(&view(&before), &view(&after)), []);
    }

    /// Twin blocks sharing one `(name, version)` identity are diffed per block: swapping their
    /// bindings leaves the *merged* version multiset identical, but the per-block multisets each
    /// move, so both rebinds are observed.
    #[test]
    fn binding_changes_observe_a_twin_identity_swap() {
        let twins_before = indoc::indoc! {r#"
            version = 4

            [[package]]
            name = "dep"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "dep"
            version = "2.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "twin"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
            dependencies = [
             "dep 1.0.0",
            ]

            [[package]]
            name = "twin"
            version = "1.0.0"
            source = "git+https://example.com/twin#abcdef"
            dependencies = [
             "dep 2.0.0",
            ]
        "#};
        let twins_after = twins_before
            .replace(
                "source = \"registry+https://github.com/rust-lang/crates.io-index\"\ndependencies = [\n \"dep 1.0.0\",",
                "source = \"registry+https://github.com/rust-lang/crates.io-index\"\ndependencies = [\n \"dep 2.0.0\",",
            )
            .replace(
                "source = \"git+https://example.com/twin#abcdef\"\ndependencies = [\n \"dep 2.0.0\",",
                "source = \"git+https://example.com/twin#abcdef\"\ndependencies = [\n \"dep 1.0.0\",",
            );
        assert_ne!(twins_after, twins_before, "the fixture edit must apply");

        let mut changes = binding_changes(&view(twins_before), &view(&twins_after));
        changes.sort_by(|a, b| a.before.cmp(&b.before));
        assert_eq!(
            changes,
            vec![
                BindingChange {
                    dependent: key("twin", "1.0.0"),
                    dependency: "dep".to_string(),
                    before: dep_target("1.0.0"),
                    after: dep_target("2.0.0"),
                    detail: None,
                },
                BindingChange {
                    dependent: crate::cargocmd::LockPackageId::new(
                        "twin",
                        "1.0.0",
                        Some("git+https://example.com/twin#abcdef"),
                    ),
                    dependency: "dep".to_string(),
                    before: dep_target("2.0.0"),
                    after: dep_target("1.0.0"),
                    detail: None,
                },
            ],
            "each twin block's rebind must be observed independently"
        );
    }

    /// Source-distinct twins can make the same move.
    /// The rows remain distinct because their full dependent identities survive observation instead
    /// of collapsing to `(name, version)`.
    #[test]
    fn binding_changes_keep_same_direction_twin_moves_distinct() {
        let twins_before = indoc::indoc! {r#"
            version = 4

            [[package]]
            name = "dep"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "dep"
            version = "2.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "twin"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
            dependencies = [
             "dep 1.0.0",
            ]

            [[package]]
            name = "twin"
            version = "1.0.0"
            source = "git+https://example.com/twin#abcdef"
            dependencies = [
             "dep 1.0.0",
            ]
        "#};
        let twins_after = twins_before.replace("\"dep 1.0.0\",", "\"dep 2.0.0\",");

        let changes = binding_changes(&view(twins_before), &view(&twins_after));
        assert_eq!(changes.len(), 2);
        assert!(changes.iter().all(|change| {
            change.before.version == "1.0.0"
                && change.after.version == "2.0.0"
                && change.dependent.name == "twin"
        }));
        let sources: std::collections::BTreeSet<_> = changes
            .iter()
            .map(|change| change.dependent.source())
            .collect();
        assert_eq!(
            sources,
            std::collections::BTreeSet::from([
                Some(crate::cargocmd::CRATES_IO_SOURCE),
                Some("git+https://example.com/twin#abcdef"),
            ])
        );
    }

    /// A same-version entry swap between two sources changes the code `rustc` receives even though
    /// the bound version is identical; the pair is reported with the source move in `detail`.
    #[test]
    fn binding_changes_observe_a_same_version_source_swap() {
        let before_text = indoc::indoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = [
             "foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
            ]

            [[package]]
            name = "foo"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "foo"
            version = "1.0.0"
            source = "git+https://example.com/foo#abcdef"
        "#};
        let after_text = before_text.replace(
            " \"foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)\",",
            " \"foo 1.0.0 (git+https://example.com/foo#abcdef)\",",
        );
        assert_ne!(after_text, before_text, "the fixture edit must apply");

        let changes = binding_changes(&view(before_text), &view(&after_text));
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].before.version, "1.0.0");
        assert_eq!(changes[0].after.version, "1.0.0");
        assert_eq!(
            changes[0].before.source(),
            Some(crate::cargocmd::CRATES_IO_SOURCE)
        );
        assert_eq!(
            changes[0].after.source(),
            Some("git+https://example.com/foo#abcdef")
        );
        let detail = changes[0].detail.as_deref().unwrap_or_default();
        assert!(
            detail.contains("git+https://example.com/foo"),
            "the source move must be spelled out: {detail}"
        );
    }

    #[test]
    fn source_swapped_package_sets_are_not_binding_only_moves() {
        let before_text = indoc::indoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = [
             "foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
            ]

            [[package]]
            name = "foo"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "foo"
            version = "2.0.0"
            source = "git+https://example.com/foo#abcdef"
        "#};
        let after_text = indoc::indoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = [
             "foo 2.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
            ]

            [[package]]
            name = "foo"
            version = "1.0.0"
            source = "git+https://example.com/foo#abcdef"

            [[package]]
            name = "foo"
            version = "2.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
        "#};

        assert!(
            binding_changes(&view(before_text), &view(after_text)).is_empty(),
            "source-free version coexistence must not disguise a package-set replacement as a rebind"
        );
    }

    #[test]
    fn cross_version_non_registry_moves_report_both_target_spellings() {
        let before_text = indoc::indoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = [
             "foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
            ]

            [[package]]
            name = "foo"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "foo"
            version = "2.0.0"
            source = "git+https://example.com/foo#abcdef"
        "#};
        let after_text = before_text.replace(
            "foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
            "foo 2.0.0 (git+https://example.com/foo#abcdef)",
        );

        let changes = binding_changes(&view(before_text), &view(&after_text));

        assert_eq!(changes.len(), 1);
        let detail = changes[0].detail.as_deref().unwrap_or_default();
        assert!(detail.contains("registry+https://github.com/rust-lang/crates.io-index"));
        assert!(detail.contains("git+https://example.com/foo#REDACTED"));
    }

    #[test]
    fn source_move_details_redact_url_secrets() {
        let before_text = indoc::indoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = [
             "foo 1.0.0 (git+https://old-token@example.com/foo#aaaaaa)",
            ]

            [[package]]
            name = "foo"
            version = "1.0.0"
            source = "git+https://old-token@example.com/foo#aaaaaa"

            [[package]]
            name = "foo"
            version = "1.0.0"
            source = "git+https://user:new-token@example.com/foo#bbbbbb"
        "#};
        let after_text = before_text.replace(
            "\"foo 1.0.0 (git+https://old-token@example.com/foo#aaaaaa)\",",
            "\"foo 1.0.0 (git+https://user:new-token@example.com/foo#bbbbbb)\",",
        );

        let changes = binding_changes(&view(before_text), &view(&after_text));
        let detail = changes
            .first()
            .and_then(|change| change.detail.as_deref())
            .unwrap_or_default();

        assert!(detail.contains("git+https://example.com/foo"));
        assert!(!detail.contains("old-token"));
        assert!(!detail.contains("new-token"));
        assert!(!detail.contains("aaaaaa"));
        assert!(!detail.contains("bbbbbb"));
    }
}
