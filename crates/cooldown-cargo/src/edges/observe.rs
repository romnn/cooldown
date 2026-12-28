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

/// A replacement of a target is a version change. Only two distinct
/// targets present throughout can hide a rebind between them.
fn possible_rebind(
    name: &str,
    before: &LockEdgeView,
    earlier: &[String],
    after: &LockEdgeView,
    later: &[String],
) -> bool {
    earlier
        .iter()
        .filter_map(|entry| before.dependency_target(name, entry))
        .filter(|from| after.contains_package(from))
        .any(|from| {
            later
                .iter()
                .filter_map(|entry| after.dependency_target(name, entry))
                .any(|to| from != to && before.contains_package(&to))
        })
}

/// The rebinds the two locks prove and whether another binding change could not be verified.
#[derive(Default)]
pub(super) struct BindingObservation {
    pub(super) changes: Vec<BindingChange>,
    pub(super) unverifiable: bool,
}

/// Bindings that moved for a dependent identified in both locks, including a proven upgrade.
///
/// The comparison uses per-block qualified-entry multisets verbatim, including source suffixes.
/// It therefore observes rebinds among entries too ambiguous to rewrite and keeps twin blocks with
/// the same `(name, version)` identity independent.
/// Vacated and adopted entries pair only where every matching of the dependent's entries pairs
/// them alike ([`forced_pairing`]); otherwise the lock cannot say which entry moved where, and
/// no rebind is claimed.
/// A pair whose entries differ only in source is a change too, between its two complete targets.
/// A pair whose entries resolve to one block is not: Cargo respells an entry with its source once
/// another source locks the same version, and the binding stays where it was.
///
/// A rebind needs one identifiable block at each end, and both blocks must coexist throughout.
/// A re-resolve that replaces a target block is covered by the lock comparison.
/// A change with unresolved endpoints or unpairable coexisting targets leaves the observation
/// unverifiable.
pub(super) fn observe_bindings(before: &LockEdgeView, after: &LockEdgeView) -> BindingObservation {
    let mut observation = BindingObservation::default();
    for ((block, dependency), after_entries) in &after.qualified {
        let earlier = before.identity(block);
        let Some(before_entries) = before.qualified.get(&(earlier.clone(), dependency.clone()))
        else {
            // A new block alone cannot identify its predecessor. Warn only if a
            // binding between surviving targets could have changed.
            if !before.contains_package(earlier) {
                observation.unverifiable |=
                    before.qualified.iter().any(|((old, name), entries)| {
                        name == dependency
                            && old.name == block.name
                            && old.source() == block.source()
                            && !after.contains_package(old)
                            && entries != after_entries
                            && possible_rebind(name, before, entries, after, after_entries)
                    });
            }
            continue;
        };
        if before_entries == after_entries {
            continue;
        }
        let vacated = multiset_difference(before_entries, after_entries);
        let adopted = multiset_difference(after_entries, before_entries);
        let (Some(from_entry), Some(to_entry)) = (vacated.first(), adopted.first()) else {
            continue;
        };
        if !forced_pairing(before_entries, &vacated, &adopted) {
            // Keep the spelling of an unresolved entry so distinct unknowns cannot cancel.
            let targets = |view: &LockEdgeView, entries: &[String]| {
                entries
                    .iter()
                    .map(|entry| {
                        view.dependency_target(dependency, entry)
                            .ok_or_else(|| entry.clone())
                    })
                    .collect::<Vec<_>>()
            };
            let before_targets = targets(before, before_entries);
            let after_targets = targets(after, after_entries);
            let departed = multiset_difference(&before_targets, &after_targets);
            let arrived = multiset_difference(&after_targets, &before_targets);
            // A respelled entry can keep the same target while another entry with the same
            // crate name moves. Both cases leave the same spellings in the lock.
            let stays = |targets: &[Result<LockPackageId, String>], view: &LockEdgeView| {
                targets.iter().all(|target| {
                    target
                        .as_ref()
                        .is_ok_and(|target| view.contains_package(target))
                })
            };
            observation.unverifiable |= departed.iter().chain(&arrived).any(Result::is_err)
                || (stays(&departed, after) && stays(&arrived, before));
            continue;
        }
        let (Some(from), Some(to)) = (
            before.dependency_target(dependency, from_entry),
            after.dependency_target(dependency, to_entry),
        ) else {
            observation.unverifiable = true;
            continue;
        };
        if from == to || !after.contains_package(&from) || !before.contains_package(&to) {
            continue;
        }
        observation
            .changes
            .extend((0..vacated.len()).map(|_| BindingChange {
                dependent: block.clone(),
                dependency: dependency.clone(),
                before: from.clone(),
                after: to.clone(),
            }));
    }
    observation
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        CHURNED_LOCK, GIT_ENTRY, GIT_SECOND_COMMIT, REGISTRY_ENTRY, git_rebind_lock, key, view,
    };
    use super::*;
    use indoc::{formatdoc, indoc};

    fn target(version: &str, source: &str) -> super::super::LockPackageId {
        super::super::LockPackageId::new("uuid", version, Some(source))
    }

    fn dep_target(version: &str) -> super::super::LockPackageId {
        super::super::LockPackageId::new("dep", version, Some(crate::cargocmd::CRATES_IO_SOURCE))
    }

    #[test]
    fn binding_changes_need_evidence_to_follow_a_moved_dependent() {
        let before = view(CHURNED_LOCK);
        let after_text = CHURNED_LOCK.replace(
            indoc! {r#"
                checksum = "aa"
                dependencies = [
                 "itoa",
                 "uuid 0.8.2","#},
            indoc! {r#"
                checksum = "aa"
                dependencies = [
                 "itoa",
                 "uuid 1.24.0","#},
        );
        assert_ne!(after_text, CHURNED_LOCK, "the fixture edit must apply");
        let after = view(&after_text);
        let changes = observe_bindings(&before, &after).changes;
        assert_eq!(
            changes,
            vec![BindingChange {
                dependent: key("diesel", "2.3.11"),
                dependency: "uuid".to_string(),
                before: target("0.8.2", crate::cargocmd::CRATES_IO_SOURCE),
                after: target("1.24.0", crate::cargocmd::CRATES_IO_SOURCE),
            }]
        );

        // Without evidence connecting the two versions, no row can say which binding moved.
        let moved_dependent = after_text.replace(
            indoc! {r#"
                name = "diesel"
                version = "2.3.11""#},
            indoc! {r#"
                name = "diesel"
                version = "2.3.12""#},
        );
        let after_moved = view(&moved_dependent);
        let observation = observe_bindings(&before, &after_moved);
        assert_eq!(observation.changes, []);
        assert!(observation.unverifiable);

        let twins = |version: &str, target: &str| {
            view(
                &CHURNED_LOCK
                    .replace("2.3.11", version)
                    .replace("1.24.0", target)
                    .replace(r#""itoa","#, &format!(r#""uuid {target}","#)),
            )
        };
        let replaced = observe_bindings(&twins("2.3.11", "1.24.0"), &twins("2.3.12", "1.24.1"));
        assert!(!replaced.unverifiable);
    }

    /// The observation diff must also see edges the policies cannot rewrite: `app` holds `uuid`
    /// through TWO renamed entries (an ambiguous pair with no `binding`), yet a move of one of them
    /// still surfaces via the qualified-entry multisets.
    #[test]
    fn binding_changes_observe_an_ambiguous_multi_entry_move() {
        let before = view(CHURNED_LOCK);
        let after_text = CHURNED_LOCK.replace(
            indoc! {r#"
                 "uuid 0.8.2",
                 "uuid 1.24.0",
                ]"#},
            indoc! {r#"
                 "uuid 0.8.2",
                 "uuid 0.8.2",
                ]"#},
        );
        assert_ne!(after_text, CHURNED_LOCK, "the fixture edit must apply");
        let after = view(&after_text);

        let changes = observe_bindings(&before, &after).changes;
        assert_eq!(
            changes,
            vec![BindingChange {
                dependent: super::super::tests::path_key("app", "0.1.0"),
                dependency: "uuid".to_string(),
                before: target("1.24.0", crate::cargocmd::CRATES_IO_SOURCE),
                after: target("0.8.2", crate::cargocmd::CRATES_IO_SOURCE),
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

        assert_eq!(observe_bindings(&view(&before), &view(&after)).changes, []);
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
                indoc! {r#"
                    source = "registry+https://github.com/rust-lang/crates.io-index"
                    dependencies = [
                     "dep 1.0.0","#},
                indoc! {r#"
                    source = "registry+https://github.com/rust-lang/crates.io-index"
                    dependencies = [
                     "dep 2.0.0","#},
            )
            .replace(
                indoc! {r#"
                    source = "git+https://example.com/twin#abcdef"
                    dependencies = [
                     "dep 2.0.0","#},
                indoc! {r#"
                    source = "git+https://example.com/twin#abcdef"
                    dependencies = [
                     "dep 1.0.0","#},
            );
        assert_ne!(twins_after, twins_before, "the fixture edit must apply");

        let mut changes = observe_bindings(&view(twins_before), &view(&twins_after)).changes;
        changes.sort_by(|a, b| a.before.cmp(&b.before));
        assert_eq!(
            changes,
            vec![
                BindingChange {
                    dependent: key("twin", "1.0.0"),
                    dependency: "dep".to_string(),
                    before: dep_target("1.0.0"),
                    after: dep_target("2.0.0"),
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
        let twins_after = twins_before.replace(r#""dep 1.0.0","#, r#""dep 2.0.0","#);

        let changes = observe_bindings(&view(twins_before), &view(&twins_after)).changes;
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
    /// the bound version is identical; the pair is a change between its two complete targets.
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
            r#" "foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)","#,
            r#" "foo 1.0.0 (git+https://example.com/foo#abcdef)","#,
        );
        assert_ne!(after_text, before_text, "the fixture edit must apply");

        let changes = observe_bindings(&view(before_text), &view(&after_text)).changes;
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
    }

    /// A rebind onto a git block is observed although the entry omits the commit: the target is
    /// the block's complete identity, which both locks hold.
    #[test]
    fn binding_changes_observe_a_rebind_onto_a_git_entry_without_its_commit() {
        let before = view(&git_rebind_lock(REGISTRY_ENTRY, ""));
        let after = view(&git_rebind_lock(GIT_ENTRY, ""));

        assert_eq!(
            observe_bindings(&before, &after).changes,
            vec![BindingChange {
                dependent: super::super::tests::path_key("app", "0.1.0"),
                dependency: "foo".to_string(),
                before: super::super::LockPackageId::new(
                    "foo",
                    "1.0.0",
                    Some(crate::cargocmd::CRATES_IO_SOURCE),
                ),
                after: super::super::LockPackageId::new(
                    "foo",
                    "1.0.0",
                    Some("git+https://example.com/foo?branch=main#abc123"),
                ),
            }]
        );
    }

    /// Two git blocks of one base source at different commits leave the commit-less entry naming
    /// neither, so no rebind is claimed onto either.
    #[test]
    fn binding_changes_claim_no_rebind_onto_an_ambiguous_git_entry() {
        let before = view(&git_rebind_lock(REGISTRY_ENTRY, GIT_SECOND_COMMIT));
        let after = view(&git_rebind_lock(GIT_ENTRY, GIT_SECOND_COMMIT));

        for (first, last) in [(&before, &after), (&after, &before)] {
            let observation = observe_bindings(first, last);
            assert_eq!(observation.changes, []);
            assert!(observation.unverifiable);
        }
        assert!(!observe_bindings(&after, &after).unverifiable);
    }

    /// A retained path entry can have the same version as an unrelated registry copy.
    /// Its unresolved spelling stays distinct from a different unresolved entry.
    #[test]
    fn a_retained_path_entry_allows_a_package_replacement() {
        let before_text = indoc::indoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = ["foo 1.0.0", "foo 2.0.0"]

            [[package]]
            name = "other"
            version = "0.1.0"
            dependencies = ["foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)"]

            [[package]]
            name = "foo"
            version = "1.0.0"

            [[package]]
            name = "foo"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "foo"
            version = "2.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
        "#};
        let before = view(before_text);
        assert_eq!(before.dependency_target("foo", "1.0.0"), None);

        let replacement = before_text.replace("2.0.0", "2.0.1");
        let observation = observe_bindings(&before, &view(&replacement));
        assert_eq!(observation.changes, []);
        assert!(!observation.unverifiable);

        let changed_path = replacement.replace("1.0.0", "1.0.1");
        let observation = observe_bindings(&before, &view(&changed_path));
        assert_eq!(observation.changes, []);
        assert!(observation.unverifiable);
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
            observe_bindings(&view(before_text), &view(after_text))
                .changes
                .is_empty(),
            "source-free version coexistence must not disguise a package-set replacement as a rebind"
        );
    }

    #[test]
    fn cross_version_non_registry_moves_keep_both_complete_targets() {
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

        let changes = observe_bindings(&view(before_text), &view(&after_text)).changes;

        assert_eq!(changes.len(), 1);
        assert_eq!(
            changes[0].before.source(),
            Some(crate::cargocmd::CRATES_IO_SOURCE)
        );
        assert_eq!(
            changes[0].after.source(),
            Some("git+https://example.com/foo#abcdef")
        );
    }
}
