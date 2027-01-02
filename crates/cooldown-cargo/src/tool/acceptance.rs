//! The acceptance rule every lock-changing resolve of an apply keeps.
//!
//! Cargo moves more than it is asked to: a precise pin may float a dependency of its target to the
//! newest version the requirements admit, and an unlocked resolve may re-lock whatever a manifest
//! edit touched.
//! Each such step is judged against the lock it started from, and a step that breaks the rule is
//! refused and rolled back by the attempt that ran it:
//!
//! 1. Every declaration of a local package that is still in the lock keeps binding its exact
//!    node, unless it binds the node a planned change moves from, in which case it may follow that
//!    change to its target.
//! 2. Every planned target already reached stays reached.
//! 3. Every planned crate not yet reached stays at its original version or reaches its target.
//!    An undeclared crate's planned upgrade the step carries off its lines, or out of the lock,
//!    counts as reached: another move settled the crate elsewhere, and the cooldown gate judges
//!    where it went.
//! 4. No crate an authored package declares gains a split it did not have, where requirers that
//!    shared a compatibility line no longer share one, unless [`Plan::allow_direct_splits`].
//!
//! A declared crate moved outside the plan is never gated as a planned direct change is, and a
//! planned crate drifting past its target can land a version younger than the cooldown permits.
//! A local package the step dropped from the lock, such as a path-patched crate the upgraded
//! graph no longer reaches, takes its declarations with it; workspace members always stay.

use super::{landed, new_direct_lines, reached};
use crate::index::CRATES_IO;
use crate::lockfile::{
    CRATES_IO_SOURCE, CargoLock, DeclaredEndpoint, DeclaredEndpoints, LockEdge, LockPackage,
    LockPackageId, LockedVersions, PackageKey,
};
use crate::version;
use cooldown_core::{Change, GeneratedMembers, Plan};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;

/// The lock one resolve step starts from, captured before the step edits any lock or manifest.
pub(super) struct ResolveBaseline {
    lock: CargoLock,
    declared: DeclaredEndpoints,
    versions: LockedVersions,
}

impl ResolveBaseline {
    /// Captures the baseline of a step about to change `lock`.
    pub(super) fn capture(lock: &CargoLock, generated: &GeneratedMembers) -> Self {
        ResolveBaseline {
            lock: lock.clone(),
            declared: lock.declared_endpoints(generated),
            versions: lock.crates_io_locked_versions(),
        }
    }

    /// Whether an authored package declares the crates.io node `name@version`.
    pub(super) fn declares_crates_io(&self, name: &str, version: &str) -> bool {
        self.declared.declares(name, version, CRATES_IO_SOURCE)
    }

    /// Whether a package the step kept lost a binding: `after` still binds it to the dependency,
    /// but to no node that [`continues`] the one it bound before.
    ///
    /// Every entry counts, whatever its source, and a move this cannot explain is a rebind.
    /// So a lock it misreads costs one more resolve, and never a binding.
    pub(super) fn rebinds(&self, after: &CargoLock, plan: &[Change]) -> bool {
        let after = after.edges();
        let mut bound: HashMap<(&str, &str), Vec<&LockEdge<'_>>> = HashMap::new();
        for edge in &after {
            let names = (edge.requirer.name.as_str(), edge.endpoint.name.as_str());
            bound.entry(names).or_default().push(edge);
        }
        self.lock.edges().iter().any(|before| {
            let LockEdge { requirer, endpoint } = before;
            let mut kept = bound
                .get(&(requirer.name.as_str(), endpoint.name.as_str()))
                .into_iter()
                .flatten()
                .filter(|edge| {
                    edge.requirer.version == requirer.version
                        && edge.requirer.source == requirer.source
                })
                .map(|edge| edge.endpoint)
                .peekable();
            // A package that no longer depends on the crate at all lost no binding.
            kept.peek().is_some() && !kept.any(|to| continues(endpoint, to, plan))
        })
    }

    /// The crates.io version that `after` binds `change`'s own declaration at past its target,
    /// on the target's compatibility line.
    ///
    /// The declaration is the binding of the change's `from` node by one of the change's
    /// `members`, the lock identities of its declaring workspace members.
    /// A member that still binds `from` kept that declaration where it was, and a version the
    /// member already bound in the baseline belongs to another of its declarations.
    pub(super) fn overshoot(
        &self,
        after: &CargoLock,
        generated: &GeneratedMembers,
        members: &[LockPackageId],
        change: &Change,
    ) -> Option<String> {
        let name = &change.package.name;
        let target = change.to.as_str();
        let from = LockPackageId::new(name, change.from.as_str(), Some(CRATES_IO_SOURCE));
        let declared_after = after.declared_endpoints(generated);
        let binds = |declared: &DeclaredEndpoints, member: &LockPackageId| {
            declared.contains(&DeclaredEndpoint {
                dependent: member.clone(),
                endpoint: from.clone(),
            })
        };
        members
            .iter()
            .filter(|member| binds(&self.declared, member) && !binds(&declared_after, member))
            .find_map(|member| {
                declared_after.iter().find_map(|moved| {
                    let version = &moved.endpoint.version;
                    (moved.dependent == *member
                        && moved.endpoint.name == *name
                        && moved.endpoint.source() == Some(CRATES_IO_SOURCE)
                        && !self.declared.contains(moved)
                        && version::major_key(version) == version::major_key(target)
                        && version::compare(version, target).is_gt())
                    .then(|| version.clone())
                })
            })
    }

    /// The first way the step that produced `after` breaks the rule for `plan`, or `None` when the
    /// step may be kept.
    pub(super) fn violation(
        &self,
        after: &CargoLock,
        generated: &GeneratedMembers,
        plan: &Plan,
    ) -> Option<Violation> {
        self.violations(after, generated, plan).next()
    }

    /// Every way the step that produced `after` breaks the rule for `plan`, first to last.
    ///
    /// The order is fixed: moved declarations in declaration order, then planned crates in plan
    /// order, then splits in identity order, so the first item is [`Self::violation`].
    /// The planned and split checks run only when the iterator reaches them.
    pub(super) fn violations<'s>(
        &'s self,
        after: &'s CargoLock,
        generated: &'s GeneratedMembers,
        plan: &'s Plan,
    ) -> impl Iterator<Item = Violation> + 's {
        let changes = &plan.changes;
        let splits = (!plan.allow_direct_splits).then_some(());
        self.declared_violations(after, generated, changes)
            .chain(std::iter::once(()).flat_map(move |()| self.planned_violations(after, changes)))
            .chain(
                splits
                    .into_iter()
                    .flat_map(move |()| self.split_violations(after, generated)),
            )
    }

    /// Each crate an authored package declares that the step split, judged as the final guard
    /// judges the whole apply.
    ///
    /// Refusing the step holds only the candidate that split the crate, where the final guard
    /// could only refuse the apply as a whole.
    fn split_violations<'s>(
        &'s self,
        after: &'s CargoLock,
        generated: &'s GeneratedMembers,
    ) -> impl Iterator<Item = Violation> + 's {
        let declared = after.declared_endpoints(generated);
        new_direct_lines(Some(&self.lock), after, generated)
            .into_iter()
            .filter(move |(source, name)| {
                declared.iter().any(|declared| {
                    declared.endpoint.name == *name
                        && declared.endpoint.source() == source.as_deref()
                })
            })
            .map(move |identity| self.split(after, generated, &identity))
    }

    fn split(
        &self,
        after: &CargoLock,
        generated: &GeneratedMembers,
        identity: &(Option<String>, String),
    ) -> Violation {
        let (source, name) = identity;
        let of_identity = |package: &LockPackage| {
            package.name == *name && package.source.as_deref() == source.as_deref()
        };
        let old_lines: BTreeSet<String> = self
            .lock
            .package
            .iter()
            .filter(|package| of_identity(package))
            .filter_map(|package| Some(version::major_key(package.version.as_deref()?).0))
            .collect();
        let mut versions: Vec<String> = after
            .package
            .iter()
            .filter(|package| of_identity(package))
            .filter_map(|package| package.version.clone())
            .collect();
        versions.sort_by(|left, right| version::compare(left, right));
        let mut retainers = BTreeSet::new();
        let mut movers = BTreeSet::new();
        for edge in after.edges() {
            let (Some(version), Some(requirer_version)) =
                (&edge.endpoint.version, &edge.requirer.version)
            else {
                continue;
            };
            if !of_identity(edge.endpoint)
                || (edge.requirer.source.is_none() && generated.contains(&edge.requirer.name))
            {
                continue;
            }
            if old_lines.contains(&version::major_key(version).0) {
                retainers.insert(PackageKey::new(&edge.requirer.name, requirer_version));
            } else {
                movers.insert(edge.requirer.name.clone());
            }
        }
        Violation::DirectSplit {
            name: name.clone(),
            versions,
            retainers: retainers.into_iter().collect(),
            movers: movers.into_iter().collect(),
        }
    }

    fn declared_violations<'s>(
        &'s self,
        after: &CargoLock,
        generated: &GeneratedMembers,
        plan: &'s [Change],
    ) -> impl Iterator<Item = Violation> + 's {
        let declared_after = after.declared_endpoints(generated);
        // Cargo writes only the packages its resolve reaches, so a dependent absent from the lock
        // is one the step no longer resolves.
        let resolved: HashSet<LockPackageId> =
            after.package.iter().filter_map(LockPackage::id).collect();
        self.declared.iter().filter_map(move |moved| {
            if !resolved.contains(&moved.dependent)
                || declared_after.contains(moved)
                || planned_movement(plan, moved)
                    .is_some_and(|movement| declared_after.contains(&movement))
            {
                return None;
            }
            let node = &moved.endpoint;
            // The node the same dependent now binds under that name, when the step rebound it.
            let to = declared_after
                .iter()
                .find(|candidate| {
                    candidate.dependent == moved.dependent
                        && candidate.endpoint.name == node.name
                        && !self.declared.contains(candidate)
                })
                .map(|candidate| candidate.endpoint.version.clone());
            Some(Violation::DeclaredMoved {
                name: node.name.clone(),
                from: node.version.clone(),
                to,
            })
        })
    }

    fn planned_violations<'s>(
        &'s self,
        after: &'s CargoLock,
        plan: &'s [Change],
    ) -> impl Iterator<Item = Violation> + 's {
        let versions = after.crates_io_locked_versions();
        plan.iter().filter_map(move |planned| {
            let name = &planned.package.name;
            let (from, target) = (planned.from.as_str(), planned.to.as_str());
            if landed(&self.versions, planned) {
                (!reached(&versions, planned)).then(|| Violation::TargetDisplaced {
                    name: name.clone(),
                    target: target.to_string(),
                })
            } else if self.has_crates_io(name, from)
                && !after.has_crates_io_package(name, from)
                && !reached(&versions, planned)
            {
                Some(Violation::PlannedDrifted {
                    name: name.clone(),
                    from: from.to_string(),
                    target: target.to_string(),
                    landed: drifted_version(after, planned),
                })
            } else {
                None
            }
        })
    }

    fn has_crates_io(&self, name: &str, version: &str) -> bool {
        self.versions
            .holds(&(name.to_string(), version::major_key(version).0), version)
    }
}

/// Whether the node `to` stands where `from` stood: a version of the same source on the same
/// compatibility line, or the target of the change of `plan` that moves `from`.
///
/// Two versions of one line never share a lock, so the first is the same copy at another version.
fn continues(from: &LockPackage, to: &LockPackage, plan: &[Change]) -> bool {
    let line = |node: &LockPackage| node.version.as_deref().map(version::major_key);
    from.source == to.source
        && (line(from) == line(to)
            || plan.iter().any(|change| {
                change.package.name == from.name
                    && from.version.as_deref() == Some(change.from.as_str())
                    && to.version.as_deref() == Some(change.to.as_str())
            }))
}

/// The binding `declared` may become under the plan: the same dependent bound to the target of the
/// planned change that moves the exact node it binds now, or `None` when no change moves it.
///
/// Only the moved node's own bindings follow the change.
/// A dependent bound to another version of the crate keeps it even when that version shares the
/// target's compatibility line, and a plan for `syn` 2 leaves a declared `syn` 1 node protected.
fn planned_movement(plan: &[Change], declared: &DeclaredEndpoint) -> Option<DeclaredEndpoint> {
    let node = &declared.endpoint;
    let source = node.source()?;
    let registry = cooldown_core::redact::source_label(source);
    plan.iter()
        .find(|change| {
            change.package.name == node.name
                && change.package.registry.as_deref().unwrap_or(CRATES_IO) == registry
                && change.from.as_str() == node.version
        })
        .map(|change| DeclaredEndpoint {
            dependent: declared.dependent.clone(),
            endpoint: LockPackageId::new(&node.name, change.to.as_str(), Some(source)),
        })
}

/// The version a drifted planned crate landed at in its source or target compatibility line.
fn drifted_version(after: &CargoLock, planned: &Change) -> Option<String> {
    let lines = [
        version::major_key(planned.from.as_str()).0,
        version::major_key(planned.to.as_str()).0,
    ];
    after
        .crates_io_versions(&planned.package.name)
        .into_iter()
        .filter(|version| lines.contains(&version::major_key(version).0))
        .max_by(|left, right| version::compare(left, right))
        .map(str::to_string)
}

/// How a resolve step breaks the acceptance rule; its text becomes the held candidate's detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Violation {
    /// A declaration of a local package still in the lock stopped binding its node without
    /// following a planned change of that node to its target.
    DeclaredMoved {
        name: String,
        from: String,
        /// The version the declaration binds afterwards, when it still binds one.
        to: Option<String>,
    },
    /// A planned crate already at its target left it.
    TargetDisplaced { name: String, target: String },
    /// A planned crate still at its original version moved without reaching its target.
    PlannedDrifted {
        name: String,
        from: String,
        target: String,
        /// The version it drifted to, when one remains in its lines.
        landed: Option<String>,
    },
    /// A crate an authored package declares gained a split: requirers that shared a
    /// compatibility line no longer share one.
    DirectSplit {
        name: String,
        /// Every version of the crate afterwards, oldest first.
        versions: Vec<String>,
        /// The requirers still binding a line the crate had before.
        retainers: Vec<PackageKey>,
        /// The requirers binding a line the step added.
        movers: Vec<String>,
    },
}

impl fmt::Display for Violation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Violation::DeclaredMoved { name, from, to } => {
                write!(formatter, "would move directly declared {name} {from}")?;
                match to {
                    Some(to) => write!(formatter, " to {to}"),
                    None => write!(formatter, " out of the lock"),
                }
            }
            Violation::TargetDisplaced { name, target } => {
                write!(
                    formatter,
                    "would move planned {name} off its target {target}"
                )
            }
            Violation::PlannedDrifted {
                name,
                from,
                target,
                landed,
            } => {
                write!(formatter, "would move planned {name} {from}")?;
                if let Some(landed) = landed {
                    write!(formatter, " to {landed}")?;
                }
                write!(formatter, " instead of its target {target}")
            }
            Violation::DirectSplit {
                name,
                versions,
                retainers,
                movers: _,
            } => {
                write!(
                    formatter,
                    "would resolve direct dependency {name} at another incompatible line ({}); ",
                    versions.join(" and ")
                )?;
                if retainers.is_empty() {
                    write!(formatter, "a dependency retains the old line")?;
                } else {
                    let retainers: Vec<String> = retainers
                        .iter()
                        .map(|retainer| format!("{} {}", retainer.name, retainer.version))
                        .collect();
                    write!(
                        formatter,
                        "the old line is retained by {}",
                        retainers.join(", ")
                    )?;
                }
                write!(
                    formatter,
                    "; align the retaining dependents' requirements and compatible releases, or keep this candidate held"
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ResolveBaseline, Violation};
    use crate::index::CRATES_IO;
    use crate::lockfile::{CargoLock, LockPackage, LockPackageId, PackageKey};
    use cooldown_core::{Change, GeneratedMembers, PackageId, Plan, UpdateKind, Version};
    use indoc::{formatdoc, writedoc};
    use std::fmt::Write as _;

    /// A lock of the authored `app` with `app_dependencies` as its entries, beside the crates.io
    /// `packages` given as `(name, version)`.
    fn lock(app_dependencies: &[&str], packages: &[(&str, &str)]) -> CargoLock {
        let entries = app_dependencies
            .iter()
            .map(|entry| format!(r#""{entry}""#))
            .collect::<Vec<_>>()
            .join(", ");
        let mut content = formatdoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = [{entries}]
        "#};
        for (name, version) in packages {
            let _ = writedoc! {content, r#"

                [[package]]
                name = "{name}"
                version = "{version}"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#};
        }
        CargoLock::parse(&content).expect("lock parses")
    }

    fn planned(name: &str, from: &str, to: &str) -> Change {
        Change {
            package: PackageId::new(crate::CARGO_ID, name, Some(CRATES_IO.to_string())),
            from: Version::new(from),
            to: Version::new(to),
            kind: UpdateKind::Patch,
            downgrade: false,
            direct: false,
            members: Vec::new(),
        }
    }

    fn violation(before: &CargoLock, after: &CargoLock, plan: &[Change]) -> Option<Violation> {
        let generated = GeneratedMembers::undeclared();
        let plan = Plan {
            changes: plan.to_vec(),
            ..Plan::default()
        };
        ResolveBaseline::capture(before, &generated).violation(after, &generated, &plan)
    }

    /// A lock of the authored `app` and the crates.io `holder`, which binds `dep` at
    /// `holder_binds`, with `dep` at each of `versions`.
    fn shared_lock(app_binds: &str, holder_binds: &str, versions: &[&str]) -> CargoLock {
        let mut content = formatdoc! {r#"
            version = 4

            [[package]]
            name = "app"
            version = "0.1.0"
            dependencies = ["{app_binds}", "holder"]

            [[package]]
            name = "holder"
            version = "1.0.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"
            dependencies = ["{holder_binds}"]
        "#};
        for version in versions {
            let _ = writedoc! {content, r#"

                [[package]]
                name = "dep"
                version = "{version}"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#};
        }
        CargoLock::parse(&content).expect("lock parses")
    }

    /// A planned move of a declared crate that leaves a dependency on the shared old line splits
    /// the crate, and the step is refused with the dependency named.
    #[test]
    fn a_step_splitting_a_declared_crate_is_refused() {
        let plan = [planned("dep", "1.0.0", "2.0.0")];
        let before = shared_lock("dep", "dep", &["1.0.0"]);
        let split = shared_lock("dep 2.0.0", "dep 1.0.0", &["1.0.0", "2.0.0"]);
        let refused = violation(&before, &split, &plan);
        assert_eq!(
            refused,
            Some(Violation::DirectSplit {
                name: "dep".to_owned(),
                versions: vec!["1.0.0".to_owned(), "2.0.0".to_owned()],
                retainers: vec![PackageKey::new("holder", "1.0.0")],
                movers: vec!["app".to_owned()],
            })
        );
        assert!(
            refused
                .map(|refused| refused.to_string())
                .is_some_and(|detail| detail.contains("the old line is retained by holder 1.0.0"))
        );

        // Moving together keeps the line shared, so the step is kept.
        let together = shared_lock("dep", "dep", &["2.0.0"]);
        assert_eq!(violation(&before, &together, &plan), None);
    }

    /// The issue #417 shape: rolling `holder` back brings in the older line of `dep` that only its
    /// older release needs, beside the line `app` declares.
    #[test]
    fn a_plan_may_allow_the_split_of_a_declared_crate() {
        let before = shared_lock("dep", "dep", &["2.0.0"]);
        let split = shared_lock("dep 2.0.0", "dep 1.0.0", &["1.0.0", "2.0.0"]);
        let generated = GeneratedMembers::undeclared();
        let baseline = ResolveBaseline::capture(&before, &generated);
        let fixing = Plan {
            changes: vec![planned("holder", "1.1.0", "1.0.0")],
            allow_direct_splits: true,
            ..Plan::default()
        };
        assert_eq!(baseline.violation(&split, &generated, &fixing), None);
        let holding = Plan {
            allow_direct_splits: false,
            ..fixing
        };
        assert!(matches!(
            baseline.violation(&split, &generated, &holding),
            Some(Violation::DirectSplit { .. })
        ));
    }

    /// The issue #55 shape: landing the planned pest family must not drag the `psm` the
    /// workspace declares itself, while the same move of a merely transitive `psm` is collateral.
    #[test]
    fn a_declared_node_outside_the_plan_keeps_its_identity() {
        let plan = [planned("pest", "2.9.2", "2.9.3")];
        let before = lock(&["pest", "psm"], &[("pest", "2.9.2"), ("psm", "0.1.32")]);
        let after = lock(&["pest", "psm"], &[("pest", "2.9.3"), ("psm", "0.1.24")]);
        assert_eq!(
            violation(&before, &after, &plan),
            Some(Violation::DeclaredMoved {
                name: "psm".to_owned(),
                from: "0.1.32".to_owned(),
                to: Some("0.1.24".to_owned()),
            })
        );

        let transitive_before = lock(&["pest"], &[("pest", "2.9.2"), ("psm", "0.1.32")]);
        let transitive_after = lock(&["pest"], &[("pest", "2.9.3"), ("psm", "0.1.24")]);
        assert_eq!(
            violation(&transitive_before, &transitive_after, &plan),
            None
        );
    }

    /// A declared crate the plan itself moves is judged by its target, not by its identity.
    #[test]
    fn a_planned_declared_node_may_reach_its_target() {
        let plan = [planned("pest", "2.9.2", "2.9.3")];
        let before = lock(&["pest"], &[("pest", "2.9.2")]);
        let after = lock(&["pest"], &[("pest", "2.9.3")]);
        assert_eq!(violation(&before, &after, &plan), None);
    }

    /// A planned target an earlier step reached may not be displaced by a later one.
    #[test]
    fn a_reached_target_stays_reached() {
        let plan = [
            planned("alpha", "1.0.0", "1.1.0"),
            planned("beta", "1.0.0", "1.1.0"),
        ];
        let before = lock(&[], &[("alpha", "1.1.0"), ("beta", "1.0.0")]);
        let displaced = lock(&[], &[("alpha", "1.2.0"), ("beta", "1.1.0")]);
        assert_eq!(
            violation(&before, &displaced, &plan),
            Some(Violation::TargetDisplaced {
                name: "alpha".to_owned(),
                target: "1.1.0".to_owned(),
            })
        );
        let kept = lock(&[], &[("alpha", "1.1.0"), ("beta", "1.1.0")]);
        assert_eq!(violation(&before, &kept, &plan), None);
    }

    /// A step that carries an undeclared planned crate off its line, or out of the lock, settled
    /// it elsewhere whether or not an earlier step had reached its target: `clap` 4.6 needs
    /// `clap_lex` 1, and `hyper` 1.13 drops `pin-utils`.
    #[test]
    fn a_step_carrying_an_undeclared_crate_off_its_line_is_kept() {
        let plan = [
            planned("clap", "4.5.53", "4.6.10"),
            planned("clap_lex", "0.7.6", "0.7.7"),
            planned("pin-utils", "0.1.0", "0.1.1"),
        ];
        let after = lock(&[], &[("clap", "4.6.10"), ("clap_lex", "1.1.2")]);
        for before in [
            lock(
                &[],
                &[
                    ("clap", "4.5.53"),
                    ("clap_lex", "0.7.7"),
                    ("pin-utils", "0.1.1"),
                ],
            ),
            lock(
                &[],
                &[
                    ("clap", "4.5.53"),
                    ("clap_lex", "0.7.6"),
                    ("pin-utils", "0.1.0"),
                ],
            ),
        ] {
            assert_eq!(violation(&before, &after, &plan), None);
        }

        // A line that left the lock and returns is no target the earlier step reached.
        let returned = lock(&[], &[("clap", "4.6.10"), ("clap_lex", "0.7.6")]);
        assert_eq!(violation(&after, &returned, &plan), None);

        // A downgrade stays bound to its target wherever another move carries the crate.
        let fixing = [Change {
            downgrade: true,
            ..planned("clap_lex", "0.7.8", "0.7.7")
        }];
        let fresh = lock(&[], &[("clap", "4.5.53"), ("clap_lex", "0.7.8")]);
        assert!(matches!(
            violation(&fresh, &after, &fixing),
            Some(Violation::PlannedDrifted { .. })
        ));
    }

    /// A planned crate still at its original version either stays there or reaches its target:
    /// `pest_derive`'s pin may not float the planned `pest` past its own target.
    #[test]
    fn an_unreached_planned_crate_stays_or_reaches_its_target() {
        let plan = [
            planned("pest", "2.9.2", "2.9.3"),
            planned("pest_derive", "2.9.2", "2.9.3"),
        ];
        let before = lock(&[], &[("pest", "2.9.2"), ("pest_derive", "2.9.2")]);
        let floated = lock(&[], &[("pest", "2.9.5"), ("pest_derive", "2.9.3")]);
        let drift = violation(&before, &floated, &plan);
        assert_eq!(
            drift,
            Some(Violation::PlannedDrifted {
                name: "pest".to_owned(),
                from: "2.9.2".to_owned(),
                target: "2.9.3".to_owned(),
                landed: Some("2.9.5".to_owned()),
            })
        );
        assert_eq!(
            drift.map(|drift| drift.to_string()).as_deref(),
            Some("would move planned pest 2.9.2 to 2.9.5 instead of its target 2.9.3")
        );

        let stayed = lock(&[], &[("pest", "2.9.2"), ("pest_derive", "2.9.3")]);
        assert_eq!(violation(&before, &stayed, &plan), None);
        let reached = lock(&[], &[("pest", "2.9.3"), ("pest_derive", "2.9.3")]);
        assert_eq!(violation(&before, &reached, &plan), None);
    }

    /// A kept package bound to another line of a dependency was rebound, unless the plan moves that
    /// very binding or the dependency only moved within its line.
    /// A dependency of the same name from another source says nothing about it.
    #[test]
    fn a_binding_on_another_line_is_a_rebind_unless_the_plan_moves_it() {
        let generated = GeneratedMembers::undeclared();
        let rebinds = |before: &CargoLock, after: &CargoLock, plan: &[Change]| {
            ResolveBaseline::capture(before, &generated).rebinds(after, plan)
        };
        let both = [("dep", "1.0.0"), ("dep", "2.0.0")];
        let newer = lock(&["dep 2.0.0"], &both);
        let older = lock(&["dep 1.0.0"], &both);
        assert!(rebinds(&newer, &older, &[]));
        assert!(rebinds(&newer, &older, &[planned("dep", "2.0.0", "2.1.0")]));
        assert!(!rebinds(
            &newer,
            &older,
            &[planned("dep", "2.0.0", "1.0.0")]
        ));
        assert!(!rebinds(&newer, &newer, &[]));
        let within = lock(&["dep"], &[("dep", "2.1.0")]);
        assert!(!rebinds(&newer, &within, &[]));

        let forked = |registry: &str| {
            let fork = "dep 2.0.0 (git+https://example.com/dep)";
            let registry =
                format!("dep {registry} (registry+https://github.com/rust-lang/crates.io-index)");
            let mut lock = lock(&[&registry, fork], &both);
            lock.package.push(LockPackage {
                name: "dep".to_owned(),
                version: Some("2.0.0".to_owned()),
                source: Some("git+https://example.com/dep#abcdef".to_owned()),
                dependencies: Vec::new(),
            });
            lock
        };
        assert!(rebinds(&forked("2.0.0"), &forked("1.0.0"), &[]));
    }

    /// A binding that leaves the registry for a copy that a `[patch]` supplies is a rebind, on
    /// whichever line that copy is.
    #[test]
    fn a_binding_moved_to_a_patched_copy_is_a_rebind() {
        let generated = GeneratedMembers::undeclared();
        let patched = |app_binds: &str, patch: &str| {
            let mut lock = lock(&[app_binds], &[("dep", "2.0.0")]);
            lock.package.push(LockPackage {
                name: "dep".to_owned(),
                version: Some(patch.to_owned()),
                source: None,
                dependencies: Vec::new(),
            });
            lock
        };
        for patch in ["1.0.0", "2.0.1"] {
            let before = patched("dep 2.0.0", patch);
            let after = patched(&format!("dep {patch}"), patch);
            let baseline = ResolveBaseline::capture(&before, &generated);
            assert!(baseline.rebinds(&after, &[]), "{patch}");
            assert!(!baseline.rebinds(&before, &[]), "{patch}");
        }
    }

    /// The protected set is concrete: a workspace that declares `syn` 1 while `syn` 2 is only
    /// transitive protects the 1.x node alone, and a plan for `syn` 2 does not release `syn` 1.
    #[test]
    fn a_declared_line_is_protected_apart_from_a_transitive_namesake() {
        let before = lock(&["syn 1.0.109"], &[("syn", "1.0.109"), ("syn", "2.0.50")]);
        let transitive_moved = lock(&["syn 1.0.109"], &[("syn", "1.0.109"), ("syn", "2.0.60")]);
        assert_eq!(violation(&before, &transitive_moved, &[]), None);

        let declared_moved = lock(&["syn 1.0.100"], &[("syn", "1.0.100"), ("syn", "2.0.60")]);
        let expected = Some(Violation::DeclaredMoved {
            name: "syn".to_owned(),
            from: "1.0.109".to_owned(),
            to: Some("1.0.100".to_owned()),
        });
        assert_eq!(violation(&before, &declared_moved, &[]), expected);
        assert_eq!(
            violation(
                &before,
                &declared_moved,
                &[planned("syn", "2.0.50", "2.0.60")]
            ),
            expected
        );
    }

    /// A generated member's entries mirror what the authored members reach, so a node only a
    /// generated member lists is not protected.
    #[test]
    fn a_generated_members_entries_are_not_declarations() {
        let projection = |version: &str| {
            let content = formatdoc! {r#"
                version = 4

                [[package]]
                name = "hack"
                version = "0.1.0"
                dependencies = ["dep"]

                [[package]]
                name = "dep"
                version = "{version}"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            "#};
            CargoLock::parse(&content).expect("lock parses")
        };
        let generated = GeneratedMembers::declared(vec!["hack".to_owned()]);
        let baseline = ResolveBaseline::capture(&projection("1.0.0"), &generated);
        assert_eq!(
            baseline.violation(&projection("1.1.0"), &generated, &Plan::default()),
            None
        );
        let authored = GeneratedMembers::undeclared();
        let baseline = ResolveBaseline::capture(&projection("1.0.0"), &authored);
        assert!(
            baseline
                .violation(&projection("1.1.0"), &authored, &Plan::default())
                .is_some()
        );
    }

    /// The overshoot a step's pin back addresses is where the change's own declaration moved: a
    /// declaring member that drops its binding of the change's `from` node for a new version past
    /// the target on the target's line.
    #[test]
    fn an_overshoot_is_where_the_changes_own_declaration_moved() {
        let generated = GeneratedMembers::undeclared();
        let change = planned("dep", "1.0.0", "2.1.0");
        let app = [LockPackageId::new("app", "0.1.0", None::<&str>)];
        let overshoot = |before: &CargoLock, after: &CargoLock, members: &[LockPackageId]| {
            ResolveBaseline::capture(before, &generated)
                .overshoot(after, &generated, members, &change)
        };
        let alone = lock(&["dep"], &[("dep", "1.0.0")]);
        let moved = lock(&["dep"], &[("dep", "2.3.0")]);

        // The declaration left 1.0.0 for 2.3.0, past the 2.1.0 target on line 2.
        assert_eq!(overshoot(&alone, &moved, &app), Some("2.3.0".to_owned()));
        // A step that lands the target, or a change no member of which declares it, has none.
        let exact = lock(&["dep"], &[("dep", "2.1.0")]);
        assert_eq!(overshoot(&alone, &exact, &app), None);
        assert_eq!(overshoot(&alone, &moved, &[]), None);

        // `app` keeps a renamed 1.0.0 declaration beside its own `dep` at 2.3.0: while 1.0.0 is
        // still bound the declaration never moved, and the 2.3.0 copy `app` already bound is
        // another declaration's even once 1.0.0 is gone.
        let both = lock(
            &["dep 1.0.0", "dep 2.3.0"],
            &[("dep", "1.0.0"), ("dep", "2.3.0")],
        );
        assert_eq!(overshoot(&both, &both, &app), None);
        assert_eq!(overshoot(&both, &moved, &app), None);
    }
}
