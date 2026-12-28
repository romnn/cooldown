//! [`EdgePolicy::Preserve`](cooldown_core::EdgePolicy::Preserve) keeps an upgrade scoped to the
//! relationships it reports.
//! It restores an eligible edge the re-resolve rebound between two *still-coexisting* versions to
//! its pre-apply binding — the churn cargo's incremental resolver introduces when a wide declared
//! range (diesel's `uuid = ">=0.7, <2.0"`) admits several locked versions and preference order
//! happens to land on a different one than last time.
//!
//! A planned move can replace the earlier target or widen the manifest requirement.
//! Restore only a surviving target or its same-line successor that the new requirement admits.

use super::{EdgeRewrite, LockEdgeView, RequirementIndex};
use crate::cargocmd::CRATES_IO_SOURCE;
use crate::version;

/// Fetch metadata only when the lock pair has a possible restoration.
pub(crate) fn has_potential_restoration(before: &LockEdgeView, after: &LockEdgeView) -> bool {
    potential_restorations(before, after).next().is_some()
}

/// The lock proves the source of each endpoint, which a version requirement alone cannot do.
fn potential_restorations<'a>(
    before: &'a LockEdgeView,
    after: &'a LockEdgeView,
) -> impl Iterator<Item = EdgeRewrite> + 'a {
    let predecessors = before.predecessors(after);
    after.bindings().filter_map(move |binding| {
        let name = binding.dependency;
        let dependent = predecessors
            .get(binding.dependent)
            .copied()
            .unwrap_or(binding.dependent);
        let earlier = before.binding(dependent, name)?;
        if earlier == binding.bound
            || before.dependency_source(name, earlier).as_deref() != Some(CRATES_IO_SOURCE)
            || after.dependency_source(name, binding.bound).as_deref() != Some(CRATES_IO_SOURCE)
        {
            return None;
        }
        let to = if after.dependency_source(name, earlier).as_deref() == Some(CRATES_IO_SOURCE) {
            earlier.to_string()
        } else {
            // A downgrade can replace uuid 1.25 with 1.24 while Cargo moves a
            // wide edge to 0.8. The replacement still preserves the earlier line.
            let line = version::major_key(earlier);
            if version::major_key(binding.bound) == line {
                return None;
            }
            after
                .crates_io_versions(name)
                .find(|candidate| version::major_key(candidate) == line)?
                .to_string()
        };
        Some(EdgeRewrite {
            dependent: binding.dependent.clone(),
            dependency: name.to_string(),
            from: binding.bound.to_string(),
            to,
        })
    })
}

/// Check against the post-apply declaration, since the dependent itself may have moved.
/// The caller applies the orphan guard via [`guard_rewrites`](super::guard_rewrites).
pub(crate) fn restorations(
    before: &LockEdgeView,
    after: &LockEdgeView,
    requirements: &RequirementIndex<'_>,
) -> Vec<EdgeRewrite> {
    potential_restorations(before, after)
        .filter(|edge| requirements.admits(&edge.dependent, &edge.dependency, &edge.from, &edge.to))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::tests::{CHURNED_LOCK, key, view};
    use super::*;
    use crate::cargocmd::{CRATES_IO_SOURCE, DeclaredRequirement, LockPackageId, ResolvedGraph};
    use indoc::indoc;
    use std::collections::{HashMap, HashSet};

    fn graph_with(requirements: &[(&str, &str, &str, &str)]) -> ResolvedGraph {
        graph_with_resolved(requirements, &["0.8.2", "1.24.0"])
    }

    /// [`graph_with`] with explicit resolved-edge versions, for fixtures whose current binding is
    /// not one of the uuid fixture's two: `admits` matches a declaration only when it resolves to
    /// the edge's *current* bound, so the versions here must include it.
    fn graph_with_resolved(
        requirements: &[(&str, &str, &str, &str)],
        resolved_versions: &[&str],
    ) -> ResolvedGraph {
        let mut declared_requirements: HashMap<LockPackageId, Vec<DeclaredRequirement>> =
            HashMap::new();
        for (name, version, dependency, requirement) in requirements {
            for resolved_version in resolved_versions.iter().copied() {
                declared_requirements
                    .entry(LockPackageId::new(
                        *name,
                        *version,
                        (*name != "app").then_some(CRATES_IO_SOURCE),
                    ))
                    .or_default()
                    .push(DeclaredRequirement {
                        dependency: (*dependency).to_string(),
                        resolved: LockPackageId::new(
                            *dependency,
                            resolved_version,
                            Some(CRATES_IO_SOURCE),
                        ),
                        requirement: (*requirement).to_string(),
                    });
            }
        }
        ResolvedGraph {
            workspace_root: camino::Utf8PathBuf::new(),
            packages: HashMap::new(),
            roots: HashSet::new(),
            generated_roots: HashSet::new(),
            edges: HashMap::new(),
            exact_pins: HashSet::new(),
            graph_ceilings: HashSet::new(),
            ceiling_requirers: HashMap::new(),
            hold_edges: HashMap::new(),
            graph_floors: HashMap::new(),
            declared_bounds: HashMap::new(),
            declared_requirements,
            rust_versions: HashMap::new(),
            member_rust_versions: Vec::new(),
        }
    }

    /// [`CHURNED_LOCK`] with diesel's uuid edge bound to 1.24.0 instead of 0.8.2.
    fn diesel_on_uuid_1() -> String {
        let lock = CHURNED_LOCK.replace(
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
        assert_ne!(
            lock, CHURNED_LOCK,
            "the fixture no longer binds diesel to uuid 0.8.2"
        );
        lock
    }

    /// Diesel's wide `uuid >=0.7,<2.0` edge was bound to 1.24.0 before
    /// the apply; the re-resolve collapsed it onto the coexisting 0.8.2.
    /// Preserve restores it.
    #[test]
    fn a_churned_wide_range_binding_is_restored() {
        let after = view(CHURNED_LOCK);
        let before_text = diesel_on_uuid_1();
        let before = view(&before_text);
        let graph = graph_with(&[("diesel", "2.3.11", "uuid", ">=0.7.0, <2.0.0")]);

        let rewrites = restorations(&before, &after, &RequirementIndex::new(&graph));

        assert_eq!(
            rewrites,
            vec![EdgeRewrite {
                dependent: key("diesel", "2.3.11"),
                dependency: "uuid".to_string(),
                from: "0.8.2".to_string(),
                to: "1.24.0".to_string(),
            }]
        );
    }

    #[test]
    fn an_unchanged_binding_is_left_alone() {
        let before = view(CHURNED_LOCK);
        let after = view(CHURNED_LOCK);
        let graph = graph_with(&[("diesel", "2.3.11", "uuid", ">=0.7.0, <2.0.0")]);
        assert_eq!(
            restorations(&before, &after, &RequirementIndex::new(&graph)),
            []
        );
    }

    /// A planned same-major move (`uuid 1.20.0` → `1.24.0`) replaces the version in the lock: the
    /// old binding target no longer exists afterwards, so the edge that followed the slot must NOT
    /// be "restored".
    #[test]
    fn a_planned_slot_move_is_not_restored() {
        // Before: diesel bound to the 1.x line at 1.20.0 (and the 1.x package is 1.20.0).
        let before_text = diesel_on_uuid_1().replace("1.24.0", "1.20.0");
        let before = view(&before_text);
        // After: the planned move replaced 1.20.0 with 1.24.0 and diesel's edge followed.
        let after_text = diesel_on_uuid_1();
        let after = view(&after_text);
        let graph = graph_with(&[("diesel", "2.3.11", "uuid", ">=0.7.0, <2.0.0")]);

        // diesel's binding moved 1.20.0 → 1.24.0, but 1.20.0 is gone from the lock: not churn.
        assert_eq!(
            restorations(&before, &after, &RequirementIndex::new(&graph)),
            []
        );
    }

    /// The fix-collapse shape: diesel's wide `uuid >=0.7,<2.0` edge was bound to `1.25.0`, a
    /// planned downgrade replaced that node with `1.24.0`, and cargo's incremental re-resolve
    /// rebound the edge onto the coexisting `0.8.2` line instead of the successor.
    /// The vanished target licenses no line change: preserve rebinds to the `1.x` successor.
    #[test]
    fn a_vanished_downgrade_target_rebinds_to_its_line_successor() {
        // Before: diesel bound to the 1.x line at 1.25.0 (the 1.x node then in the lock).
        let before_text = diesel_on_uuid_1().replace("1.24.0", "1.25.0");
        let before = view(&before_text);
        // After: the downgrade landed 1.24.0 in the slot and the edge collapsed onto 0.8.2.
        let after = view(CHURNED_LOCK);
        let graph = graph_with(&[("diesel", "2.3.11", "uuid", ">=0.7.0, <2.0.0")]);

        assert!(has_potential_restoration(&before, &after));
        let rewrites = restorations(&before, &after, &RequirementIndex::new(&graph));

        assert_eq!(
            rewrites,
            vec![EdgeRewrite {
                dependent: key("diesel", "2.3.11"),
                dependency: "uuid".to_string(),
                from: "0.8.2".to_string(),
                to: "1.24.0".to_string(),
            }]
        );
    }

    /// The vanished line has no surviving successor (the downgrade removed the 1.x node
    /// entirely): the edge legitimately collapsed onto the only remaining version.
    #[test]
    fn a_vanished_line_without_a_successor_is_left_alone() {
        let before_text = diesel_on_uuid_1().replace("1.24.0", "1.25.0");
        let before = view(&before_text);
        let after_text = CHURNED_LOCK.replace(" \"uuid 1.24.0\",\n", "").replace(
            indoc! {r#"

                    [[package]]
                    name = "uuid"
                    version = "1.24.0"
                    source = "registry+https://github.com/rust-lang/crates.io-index"
                    checksum = "dd"
                "#},
            "\n",
        );
        assert!(!after_text.contains("1.24.0"));
        let after = view(&after_text);
        let graph = graph_with(&[("diesel", "2.3.11", "uuid", ">=0.7.0, <2.0.0")]);

        assert_eq!(
            restorations(&before, &after, &RequirementIndex::new(&graph)),
            []
        );
    }

    /// The successor no longer satisfies the dependent's requirement (a narrowed range that only
    /// admits the old line): the collapse is the resolver's only valid answer.
    #[test]
    fn a_successor_outside_the_requirement_is_not_forced() {
        let before_text = diesel_on_uuid_1().replace("1.24.0", "1.25.0");
        let before = view(&before_text);
        let after = view(CHURNED_LOCK);
        let graph = graph_with(&[("diesel", "2.3.11", "uuid", "^0.8")]);

        assert_eq!(
            restorations(&before, &after, &RequirementIndex::new(&graph)),
            []
        );
    }

    /// A cross-major planned move rewrote the manifest requirement; the old binding still exists
    /// (another consumer keeps it) but no longer satisfies the requirement — not churn either.
    #[test]
    fn a_widened_requirement_blocks_restoration() {
        let before_text = diesel_on_uuid_1();
        // Before: diesel bound 0.8.2; after: bound 1.24.0; requirement now demands ^1.
        let before = view(CHURNED_LOCK);
        let after = view(&before_text);
        let graph = graph_with(&[("diesel", "2.3.11", "uuid", "^1")]);

        assert_eq!(
            restorations(&before, &after, &RequirementIndex::new(&graph)),
            []
        );
    }

    /// No declared requirement is known for the edge (metadata gap): no license to rewrite.
    #[test]
    fn an_unknown_requirement_blocks_restoration() {
        let after = view(CHURNED_LOCK);
        let before_text = diesel_on_uuid_1();
        let before = view(&before_text);
        let graph = graph_with(&[]);

        assert_eq!(
            restorations(&before, &after, &RequirementIndex::new(&graph)),
            []
        );
    }

    #[test]
    fn a_source_change_is_not_restored_as_a_crates_io_rebind() {
        let before_text = indoc::indoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = [
             "foo 1.0.0",
            ]

            [[package]]
            name = "foo"
            version = "0.9.0"
            source = "git+https://example.com/foo#abcdef"

            [[package]]
            name = "foo"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
        "#};
        let after_text = before_text.replace(r#""foo 1.0.0","#, r#""foo 0.9.0","#);
        let graph = graph_with(&[("app", "0.1.0", "foo", ">=0.9, <2")]);

        assert!(
            restorations(
                &view(before_text),
                &view(&after_text),
                &RequirementIndex::new(&graph),
            )
            .is_empty(),
            "a source-changing move is outside the crates.io edge policy"
        );
    }

    #[test]
    fn git_dependent_joins_metadata_and_lock_source_spellings() {
        let before = indoc! {r#"
            version = 4

            [[package]]
            name = "dep"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "dep"
            version = "1.1.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "ort"
            version = "2.0.0"
            source = "git+https://example.com/ort?branch=chore%2Fort-rc-12#abcdef"
            dependencies = [
             "dep 1.0.0",
            ]
        "#};
        let after = before.replace(r#""dep 1.0.0","#, r#""dep 1.1.0","#);
        let graph = crate::cargocmd::Cargo::build_graph_from_json(indoc! {r#"
            {
                "packages": [
                    {
                        "id": "git+https://example.com/ort?branch=chore%2Fort-rc-12#abcdef",
                        "name": "ort",
                        "version": "2.0.0",
                        "source": "git+https://example.com/ort?branch=chore/ort-rc-12#abcdef",
                        "dependencies": [{"name": "dep", "req": "^1"}]
                    },
                    {
                        "id": "dep 1.1.0 (registry+https://github.com/rust-lang/crates.io-index)",
                        "name": "dep",
                        "version": "1.1.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": []
                    }
                ],
                "workspace_members": [],
                "workspace_root": "/workspace",
                "resolve": {"nodes": [{
                    "id": "git+https://example.com/ort?branch=chore%2Fort-rc-12#abcdef",
                    "deps": [{
                        "name": "dep",
                        "pkg": "dep 1.1.0 (registry+https://github.com/rust-lang/crates.io-index)"
                    }]
                }]}
            }
        "#});

        let rewrites = restorations(&view(before), &view(&after), &RequirementIndex::new(&graph));

        assert_eq!(rewrites.len(), 1);
        assert_eq!(
            rewrites[0].dependent.source(),
            Some("git+https://example.com/ort?branch=chore%2Fort-rc-12#abcdef")
        );
        assert_eq!(
            (rewrites[0].from.as_str(), rewrites[0].to.as_str()),
            ("1.1.0", "1.0.0")
        );
    }
}
