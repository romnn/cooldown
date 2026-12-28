//! Per-copy accounting of a pnpm resolve from the exact bindings both locks prove.
//!
//! A name can resolve to several copies, each bound by its own incoming edges.
//! Each copy is judged by the continuations of the requirements that bound it, the same ones the
//! lock comparison reports as moves.

use super::continuations::{Continuation, Outcome, continuations};
use super::{Holder, Image, ParsedLock, snapshot_package};
use cooldown_core::{Change, Result};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// The most dependents a report detail names before it summarizes the rest.
const NAMED_DEPENDENTS: usize = 3;

/// How reports name the holder of a requirement, with peer context stripped.
fn label(holder: &Holder) -> String {
    match holder {
        Holder::Importer(path) => format!("importer `{path}`"),
        Holder::Snapshot(_) => snapshot_package(holder).map_or_else(
            || "package snapshot".to_owned(),
            |(name, version)| format!("{name}@{version}"),
        ),
    }
}

/// Where one edge that bound a copy before the resolve went.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fate {
    /// The edge binds this version after the resolve, the copy's own version when it stayed.
    Bound(String),
    /// The locks do not prove where the requirement went on. It may bind this version, or one
    /// they do not name.
    Unpaired(Option<String>),
}

/// One edge into a copy, judged across the resolve.
#[derive(Debug, Clone)]
struct EdgeFate {
    dependent: Option<String>,
    holder: String,
    name: String,
    from: String,
    fate: Fate,
}

/// What a resolve did to the incoming edges of each copy in its starting lock.
#[derive(Debug, Default)]
pub struct CopyLedger {
    fates: Vec<EdgeFate>,
    /// Every `(name, version)` an edge binds before the resolve.
    bound_before: HashSet<(String, String)>,
    /// The records binding each `(name, version)` after the resolve, as reports name them.
    binders_after: BTreeMap<(String, String), BTreeSet<String>>,
}

impl CopyLedger {
    /// Reads the edges of the lock `before` the resolve (`None` without one) and `after` it.
    ///
    /// # Errors
    ///
    /// Returns the lock parse error of either side.
    pub(crate) fn read(before: Option<&str>, after: &str) -> Result<Self> {
        let before = Image::of(&ParsedLock::read(before.unwrap_or_default())?);
        let after = Image::of(&ParsedLock::read(after)?);
        Ok(Self::from_images(&before, &after))
    }

    fn from_images(before: &Image, after: &Image) -> Self {
        let mut ledger = Self::default();
        for (requirement, bound) in &after.bindings {
            if let Some(target) = &bound.release {
                ledger
                    .binders_after
                    .entry((target.name.clone(), target.version.clone()))
                    .or_default()
                    .insert(label(&requirement.holder));
            }
        }
        for target in before
            .bindings
            .values()
            .filter_map(|bound| bound.release.as_ref())
        {
            ledger
                .bound_before
                .insert((target.name.clone(), target.version.clone()));
        }

        for Continuation {
            requirement,
            from,
            outcome,
        } in continuations(before, after)
        {
            // A bound edge is named by the record that holds it now
            let (holder, fate) = match outcome {
                Outcome::Proven(now, Some(to)) if from.same_package(to) => {
                    (&now.holder, Fate::Bound(to.version.clone()))
                }
                Outcome::Possible(Some(to)) if from.same_package(to) => {
                    let version = Some(to.version.clone());
                    (&requirement.holder, Fate::Unpaired(version))
                }
                // The key binds another package now, so the requirement is gone
                Outcome::Proven(_, Some(to)) | Outcome::Possible(Some(to))
                    if from.name != to.name =>
                {
                    continue;
                }
                Outcome::Proven(..) | Outcome::Possible(_) => {
                    (&requirement.holder, Fate::Unpaired(None))
                }
            };
            ledger.fates.push(EdgeFate {
                dependent: snapshot_package(holder).map(|(name, _)| name.to_owned()),
                holder: label(holder),
                name: from.name.clone(),
                from: from.version.clone(),
                fate,
            });
        }
        ledger
    }

    /// What the resolve did to the copy `change` moves, judged by every edge that bound it.
    pub(crate) fn landing(&self, change: &Change) -> CopyLanding {
        let name = change.package.name.as_str();
        let (from, to) = (change.from.as_str(), change.to.as_str());
        let release = |version: &str| (name.to_string(), version.to_string());
        let mut landing = CopyLanding {
            recorded: self.bound_before.contains(&release(from)),
            remains: self.binders_after.contains_key(&release(from)),
            ..CopyLanding::default()
        };
        let mut agreeing = BTreeSet::new();
        for edge in self
            .fates
            .iter()
            .filter(|edge| edge.name == name && edge.from == from)
        {
            match &edge.fate {
                Fate::Bound(version) if version == to => {
                    landing.reached.insert(edge.holder.clone());
                }
                Fate::Bound(version) => {
                    landing
                        .behind
                        .entry(edge.holder.clone())
                        .or_default()
                        .insert(version.clone());
                    if let Some(name) = &edge.dependent {
                        landing.holders.insert(name.clone());
                    }
                }
                Fate::Unpaired(version) => {
                    let unpaired = if version.as_deref() == Some(to) {
                        &mut agreeing
                    } else {
                        &mut landing.unpaired
                    };
                    unpaired.insert(edge.holder.clone());
                }
            }
        }
        // A requirement that can only bind the target too takes nothing from a proven move, and
        // proves none
        if landing.reached.is_empty() {
            landing.unpaired.append(&mut agreeing);
        }
        if !self.bound_before.contains(&release(to)) {
            landing.added_by = self
                .binders_after
                .get(&release(to))
                .cloned()
                .unwrap_or_default();
        }
        landing
    }
}

/// What a resolve did to one planned copy, read from the edges that bound it
/// ([`CopyLedger::landing`]).
#[derive(Debug, Default)]
pub(crate) struct CopyLanding {
    /// Whether any edge bound the copy before the resolve.
    recorded: bool,
    /// The records whose edge moved to exactly the planned target.
    reached: BTreeSet<String>,
    /// The records whose edge binds another version, with the versions it binds.
    behind: BTreeMap<String, BTreeSet<String>>,
    /// The names of the packages among `behind`.
    holders: BTreeSet<String>,
    /// The records whose edge the lock does not pair.
    unpaired: BTreeSet<String>,
    /// The records binding a copy at the target the lock did not hold before: a copy added
    /// elsewhere when no edge of the planned copy moved there.
    added_by: BTreeSet<String>,
    /// Whether a record still binds the copy's own version.
    remains: bool,
}

impl CopyLanding {
    /// Whether the copy left the lock with every requirement that bound it, so its planned move has
    /// nothing left to move.
    pub(crate) fn left_the_lock(&self) -> bool {
        self.recorded
            && !self.remains
            && self.reached.is_empty()
            && self.behind.is_empty()
            && self.unpaired.is_empty()
    }

    /// A new consumer can keep the old copy even when all its original consumers moved
    /// to the target or dropped their requirement.
    pub(crate) fn replaced(&self) -> bool {
        !self.remains
            && !self.reached.is_empty()
            && self.behind.is_empty()
            && self.unpaired.is_empty()
    }

    /// Whether the edges explain a copy the resolve did not replace in more detail than an
    /// ordinary hold: it advanced for only some dependents, its dependents settled at several
    /// versions, the lock does not pair one of its edges, or a copy at the target was added for
    /// other dependents.
    pub(crate) fn explains_hold(&self) -> bool {
        self.recorded
            && !self.replaced()
            && (!self.reached.is_empty()
                || (!self.behind.is_empty() && self.settled().is_none())
                || !self.unpaired.is_empty()
                || !self.added_by.is_empty())
    }

    /// The one version every edge left behind binds, `None` when no edge was left behind or they
    /// bind several.
    pub(crate) fn settled(&self) -> Option<&str> {
        let versions: BTreeSet<&str> = self.behind.values().flatten().map(String::as_str).collect();
        match versions.into_iter().collect::<Vec<_>>().as_slice() {
            [version] => Some(version),
            _ => None,
        }
    }

    /// The first package left behind, the requirer whose range kept the copy.
    pub(crate) fn holder(&self) -> Option<&str> {
        self.holders.first().map(String::as_str)
    }

    /// The hold detail for a copy the resolve did not replace ([`Self::explains_hold`]).
    pub(crate) fn hold_detail(&self, change: &Change) -> String {
        let name = change.package.name.as_str();
        let (from, to) = (change.from.as_str(), change.to.as_str());
        let mut parts = Vec::new();
        if !self.reached.is_empty() {
            parts.push(format!(
                "the {name} {from} copy moved to {to} only for {}",
                listed(self.reached.iter().cloned())
            ));
        }
        for (holders, versions) in &self.behind {
            parts.push(format!(
                "{holders} still resolves {name} {}",
                versions.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        if !self.unpaired.is_empty() {
            parts.push(format!(
                "the lock does not pair the {name} {from} requirement of {} with a new version",
                listed(self.unpaired.iter().cloned())
            ));
        }
        if self.reached.is_empty() && !self.added_by.is_empty() {
            parts.push(format!(
                "{name} {to} is a new copy, bound by {}",
                listed(self.added_by.iter().cloned())
            ));
        }
        parts.join("; ")
    }
}

/// Names up to [`NAMED_DEPENDENTS`] labels and counts the rest.
fn listed(labels: impl Iterator<Item = String>) -> String {
    let labels: Vec<String> = labels.collect();
    match labels.split_at_checked(NAMED_DEPENDENTS) {
        Some((named, rest)) if !rest.is_empty() => {
            format!("{} and {} more", named.join(", "), rest.len())
        }
        _ => labels.join(", "),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::lock::{NodeLock, Pnpm};
    use color_eyre::eyre;
    use cooldown_core::{FileImages, LockRelease, PackageId, UpdateKind, Version};
    use indoc::{formatdoc, indoc};

    fn ledger(before: &str, after: &str) -> eyre::Result<CopyLedger> {
        Ok(CopyLedger::read(Some(before), after)?)
    }

    /// A transitive change, which carries no declaring members.
    fn transitive(name: &str, from: &str, to: &str) -> Change {
        Change {
            package: PackageId::new(Pnpm::ID, name, None),
            from: Version::new(from),
            to: Version::new(to),
            kind: UpdateKind::Minor,
            downgrade: false,
            direct: false,
            members: Vec::new(),
        }
    }

    /// The issue's `seroval` shape: the root importer's 1.7.4 copy moves to 1.7.5, while the 1.6.11
    /// copy `solid-js` and `seroval-plugins` bind moves to 1.6.12, as `solid-js` itself moves to
    /// 1.9.18 and `seroval-plugins` keeps its version under a new peer context.
    pub(crate) const SEROVAL_BEFORE: &str = indoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              seroval:
                specifier: ^1.5.6
                version: 1.7.4
              seroval-plugins:
                specifier: ^1.5.6
                version: 1.7.4(seroval@1.7.4)
              solid-js:
                specifier: ^1.9.14
                version: 1.9.17

        packages:

          seroval-plugins@1.6.12:
            resolution: {integrity: sha512-a}

          seroval-plugins@1.7.4:
            resolution: {integrity: sha512-b}

          seroval@1.6.11:
            resolution: {integrity: sha512-c}

          seroval@1.7.4:
            resolution: {integrity: sha512-d}

          solid-js@1.9.17:
            resolution: {integrity: sha512-e}

        snapshots:

          seroval-plugins@1.6.12(seroval@1.6.11):
            dependencies:
              seroval: 1.6.11

          seroval-plugins@1.7.4(seroval@1.7.4):
            dependencies:
              seroval: 1.7.4

          seroval@1.6.11: {}

          seroval@1.7.4: {}

          solid-js@1.9.17:
            dependencies:
              seroval: 1.6.11
              seroval-plugins: 1.6.12(seroval@1.6.11)
    "};

    pub(crate) const SEROVAL_AFTER: &str = indoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              seroval:
                specifier: ^1.5.6
                version: 1.7.5
              seroval-plugins:
                specifier: ^1.5.6
                version: 1.7.6(seroval@1.7.5)
              solid-js:
                specifier: ^1.9.14
                version: 1.9.18

        packages:

          seroval-plugins@1.6.12:
            resolution: {integrity: sha512-a}

          seroval-plugins@1.7.6:
            resolution: {integrity: sha512-f}

          seroval@1.6.12:
            resolution: {integrity: sha512-g}

          seroval@1.7.5:
            resolution: {integrity: sha512-h}

          solid-js@1.9.18:
            resolution: {integrity: sha512-i}

        snapshots:

          seroval-plugins@1.6.12(seroval@1.6.12):
            dependencies:
              seroval: 1.6.12

          seroval-plugins@1.7.6(seroval@1.7.5):
            dependencies:
              seroval: 1.7.5

          seroval@1.6.12: {}

          seroval@1.7.5: {}

          solid-js@1.9.18:
            dependencies:
              seroval: 1.6.12
              seroval-plugins: 1.6.12(seroval@1.6.12)
    "};

    /// Both holders of the 1.6.11 copy changed their key: `solid-js` its version, which the
    /// importer's own move proves, and `seroval-plugins` 1.6.12 its peer context, which the moved
    /// `solid-js` proves in turn. Each keeps its requirement at 1.6.12, so that copy replaced
    /// 1.6.11 and 1.7.5 did not.
    #[test]
    fn changed_holders_keep_their_requirements() -> eyre::Result<()> {
        let ledger = ledger(SEROVAL_BEFORE, SEROVAL_AFTER)?;
        let landed = ledger.landing(&transitive("seroval", "1.6.11", "1.6.12"));
        assert!(landed.replaced(), "{landed:?}");
        assert_eq!(
            landed.reached,
            BTreeSet::from(["seroval-plugins@1.6.12".into(), "solid-js@1.9.18".into()])
        );

        let missed = ledger.landing(&transitive("seroval", "1.6.11", "1.7.5"));
        assert!(!missed.replaced(), "{missed:?}");
        assert_eq!(missed.settled(), Some("1.6.12"));
        Ok(())
    }

    /// The issue's `inline-style-parser` shape: `style-to-object` 1.0.14 keeps 0.2.7, and only a new
    /// `style-to-object` 2.0.2 binds the new 0.2.9 copy, which is a copy added elsewhere.
    #[test]
    fn a_target_copy_added_for_another_dependent_is_no_move() -> eyre::Result<()> {
        let before = indoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  style-to-js:
                    specifier: ^1.1.21
                    version: 1.1.21

            packages:

              inline-style-parser@0.2.7:
                resolution: {integrity: sha512-a}

              style-to-js@1.1.21:
                resolution: {integrity: sha512-b}

              style-to-object@1.0.14:
                resolution: {integrity: sha512-c}

            snapshots:

              inline-style-parser@0.2.7: {}

              style-to-js@1.1.21:
                dependencies:
                  style-to-object: 1.0.14

              style-to-object@1.0.14:
                dependencies:
                  inline-style-parser: 0.2.7
        "};
        let after = indoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  style-to-js:
                    specifier: ^1.1.21
                    version: 1.1.21
                  style-to-object:
                    specifier: ^2.0.2
                    version: 2.0.2

            packages:

              inline-style-parser@0.2.7:
                resolution: {integrity: sha512-a}

              inline-style-parser@0.2.9:
                resolution: {integrity: sha512-d}

              style-to-js@1.1.21:
                resolution: {integrity: sha512-b}

              style-to-object@1.0.14:
                resolution: {integrity: sha512-c}

              style-to-object@2.0.2:
                resolution: {integrity: sha512-e}

            snapshots:

              inline-style-parser@0.2.7: {}

              inline-style-parser@0.2.9: {}

              style-to-js@1.1.21:
                dependencies:
                  style-to-object: 1.0.14

              style-to-object@1.0.14:
                dependencies:
                  inline-style-parser: 0.2.7

              style-to-object@2.0.2:
                dependencies:
                  inline-style-parser: 0.2.9
        "};
        let ledger = ledger(before, after)?;

        let planned = transitive("inline-style-parser", "0.2.7", "0.2.9");
        let landing = ledger.landing(&planned);
        assert!(!landing.replaced(), "{landing:?}");
        assert!(landing.explains_hold(), "{landing:?}");
        assert_eq!(landing.holder(), Some("style-to-object"));
        assert_eq!(
            landing.hold_detail(&planned),
            "style-to-object@1.0.14 still resolves inline-style-parser 0.2.7; \
             inline-style-parser 0.2.9 is a new copy, bound by style-to-object@2.0.2"
        );
        Ok(())
    }

    /// Two dependents of one copy, `p` and `q`, around a planned move of `leaf`.
    pub(crate) fn shared_copy(p_binds: &str, q_binds: &str) -> String {
        let leaves: BTreeSet<&str> = BTreeSet::from([p_binds, q_binds]);
        let leaves = leaves
            .into_iter()
            .map(|version| {
                // The entry's YAML indentation is part of its text, which indoc! would strip.
                // ast-grep-ignore: rust-multiline-string-needs-indoc
                format!("\n  leaf@{version}:\n    resolution: {{integrity: sha512-{version}}}\n")
            })
            .collect::<Vec<_>>()
            .concat();
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  p:
                    specifier: ^1.0.0
                    version: 1.0.0
                  q:
                    specifier: ^1.0.0
                    version: 1.0.0

            packages:

              p@1.0.0:
                resolution: {{integrity: sha512-p}}

              q@1.0.0:
                resolution: {{integrity: sha512-q}}
            {}
            snapshots:

              p@1.0.0:
                dependencies:
                  leaf: {}

              q@1.0.0:
                dependencies:
                  leaf: {}
            ",
            leaves,
            p_binds,
            q_binds,
        }
    }

    /// A copy replaced for every dependent lands; one advanced for only some dependents does not,
    /// and each dependent's own move is a move of its own.
    #[test]
    fn a_copy_advanced_for_only_some_dependents_is_not_replaced() -> eyre::Result<()> {
        let planned = transitive("leaf", "1.0.0", "1.2.0");

        // Replaced for both
        let replaced = ledger(
            &shared_copy("1.0.0", "1.0.0"),
            &shared_copy("1.2.0", "1.2.0"),
        )?;
        assert!(replaced.landing(&planned).replaced());

        // Partly advanced
        let partly = ledger(
            &shared_copy("1.0.0", "1.0.0"),
            &shared_copy("1.2.0", "1.0.1"),
        )?;
        let landing = partly.landing(&planned);
        assert!(!landing.replaced(), "{landing:?}");
        assert!(landing.explains_hold(), "{landing:?}");
        assert_eq!(
            landing.hold_detail(&planned),
            "the leaf 1.0.0 copy moved to 1.2.0 only for p@1.0.0; q@1.0.0 still resolves leaf 1.0.1"
        );

        // Overshoot: the planned target is exact
        let overshot = ledger(
            &shared_copy("1.0.0", "1.0.0"),
            &shared_copy("1.3.0", "1.3.0"),
        )?;
        assert!(!overshot.landing(&planned).replaced());
        Ok(())
    }

    /// A surviving requirement needs proof of both its holder and the target it names.
    #[test]
    fn an_unproven_requirement_blocks_partial_credit() -> eyre::Result<()> {
        let before = shared_copy("1.0.0", "1.0.0");
        let after = shared_copy("1.2.0", "1.2.0");
        let planned = transitive("leaf", "1.0.0", "1.2.0");
        for unproven in [
            after.replacen("leaf: 1.2.0", "leaf: 1.2.0(missing@1.0.0)", 1),
            after.replacen("leaf: 1.2.0", "leaf: link:../leaf", 1),
            after
                .replacen("leaf: 1.2.0", "leaf: link:../leaf", 1)
                .replace("p@1.0.0", "p@1.1.0")
                .replacen("version: 1.0.0", "version: 1.1.0", 1),
        ] {
            let landing = ledger(&before, &unproven)?.landing(&planned);
            assert!(!landing.replaced(), "{landing:?}");
            assert_eq!(landing.unpaired, BTreeSet::from(["p@1.0.0".into()]));
            assert_eq!(landing.reached, BTreeSet::from(["q@1.0.0".into()]));
        }
        Ok(())
    }

    /// `p` was replaced under its key, or moved `leaf` to another group, so the lock does not prove
    /// where its requirement went on, only that it may bind what `p` binds now.
    /// That takes nothing from the move `q` proves where it is the same target, and proves none.
    #[test]
    fn an_unproven_requirement_counts_only_where_it_may_bind_another_version() -> eyre::Result<()> {
        let planned = transitive("leaf", "1.0.0", "1.2.0");
        let judge = |p_binds: &str, q_binds: &str| -> eyre::Result<[CopyLanding; 2]> {
            let before = shared_copy("1.0.0", "1.0.0");
            let after = shared_copy(p_binds, q_binds);
            let (header, snapshots) = after
                .split_once("snapshots:")
                .expect("fixture has snapshots");
            let regrouped = snapshots.replacen("dependencies:", "optionalDependencies:", 1);
            let replaced = ledger(&before, &after.replace("sha512-p", "sha512-other"))?;
            let regrouped = ledger(&before, &format!("{header}snapshots:{regrouped}"))?;
            Ok([replaced.landing(&planned), regrouped.landing(&planned)])
        };
        for landing in judge("1.2.0", "1.2.0")? {
            assert!(landing.replaced(), "{landing:?}");
            assert_eq!(landing.reached, BTreeSet::from(["q@1.0.0".into()]));
        }
        for landing in judge("1.3.0", "1.2.0")? {
            assert!(!landing.replaced(), "{landing:?}");
            assert_eq!(landing.unpaired, BTreeSet::from(["p@1.0.0".into()]));
        }
        for landing in judge("1.2.0", "1.0.0")? {
            assert!(!landing.replaced(), "{landing:?}");
            assert_eq!(landing.unpaired, BTreeSet::from(["p@1.0.0".into()]));
        }
        Ok(())
    }

    /// An alias pointing at another package takes its earlier edge out of the copy's evidence.
    #[test]
    fn a_retargeted_alias_drops_its_earlier_edge() -> eyre::Result<()> {
        let before = shared_copy("1.0.0", "1.0.0");
        let after = shared_copy("1.2.0", "1.2.0").replacen("leaf: 1.2.0", "leaf: other@1.2.0", 1);
        let landing = ledger(&before, &after)?.landing(&transitive("leaf", "1.0.0", "1.2.0"));

        assert!(landing.replaced(), "{landing:?}");
        assert_eq!(landing.reached, BTreeSet::from(["q@1.0.0".into()]));
        Ok(())
    }

    /// Two persisting copies of one dependent that each move their own binding are two moves, not
    /// one chained across them: the aggregate `{1.0, 1.1} → {1.1, 1.2}` would read as 1.0 → 1.2,
    /// so no copy's planned 1.0 → 1.2 is credited.
    #[test]
    fn persisting_dependent_copies_move_their_own_bindings() -> eyre::Result<()> {
        let lock = |first: &str, second: &str| {
            formatdoc! {"
                    lockfileVersion: '9.0'

                    importers:

                      .:
                        dependencies:
                          p:
                            specifier: ^1.0.0
                            version: 1.0.0
                          q:
                            specifier: ^2.0.0
                            version: 2.0.0

                    packages:

                      p@1.0.0:
                        resolution: {{integrity: sha512-p}}

                      p@2.0.0:
                        resolution: {{integrity: sha512-r}}

                      leaf@{first}:
                        resolution: {{integrity: sha512-{first}}}

                      leaf@{second}:
                        resolution: {{integrity: sha512-{second}}}

                    snapshots:

                      p@1.0.0:
                        dependencies:
                          leaf: {first}

                      p@2.0.0:
                        dependencies:
                          leaf: {second}

                      q@2.0.0:
                        dependencies:
                          p: 2.0.0
                "}
        };
        let ledger = ledger(&lock("1.0.0", "1.1.0"), &lock("1.1.0", "1.2.0"))?;

        assert!(
            ledger
                .landing(&transitive("leaf", "1.0.0", "1.1.0"))
                .replaced()
        );
        // p@2 moved its edge, but p@1 now needs the very version it left.
        let rebound = ledger.landing(&transitive("leaf", "1.1.0", "1.2.0"));
        assert_eq!(rebound.reached, BTreeSet::from(["p@2.0.0".into()]));
        assert!(!rebound.replaced(), "{rebound:?}");
        assert!(
            !ledger
                .landing(&transitive("leaf", "1.0.0", "1.2.0"))
                .replaced()
        );
        Ok(())
    }

    /// A snapshot whose peer context changed keeps its requirement where a requirement both locks
    /// hold leads to it: the importer's own for `plugin` 7.1.0, and that of `host`, which stayed,
    /// for `plugin` 7.2.0.
    #[test]
    fn rewritten_peer_contexts_keep_their_requirements() -> eyre::Result<()> {
        let lock = |old: &str, new: &str| {
            formatdoc! {"
                lockfileVersion: '9.0'

                importers:

                  .:
                    dependencies:
                      host:
                        specifier: ^1.0.0
                        version: 1.0.0
                      plugin:
                        specifier: ^7.1.0
                        version: 7.1.0(core@{new})

                packages:

                  host@1.0.0:
                    resolution: {{integrity: sha512-h}}

                  plugin@7.1.0:
                    resolution: {{integrity: sha512-p}}

                  plugin@7.2.0:
                    resolution: {{integrity: sha512-q}}

                  core@{old}:
                    resolution: {{integrity: sha512-old}}

                  core@{new}:
                    resolution: {{integrity: sha512-new}}

                snapshots:

                  core@{old}: {{}}

                  core@{new}: {{}}

                  host@1.0.0:
                    dependencies:
                      plugin: 7.2.0(core@{old})

                  plugin@7.1.0(core@{new}):
                    dependencies:
                      core: {new}

                  plugin@7.2.0(core@{old}):
                    dependencies:
                      core: {old}
            "}
        };
        let ledger = ledger(&lock("7.29.7", "8.0.9"), &lock("7.29.8", "8.0.10"))?;

        for (from, to, plugin) in [
            ("7.29.7", "7.29.8", "plugin@7.2.0"),
            ("8.0.9", "8.0.10", "plugin@7.1.0"),
        ] {
            let landing = ledger.landing(&transitive("core", from, to));
            assert!(landing.replaced(), "{landing:?}");
            assert_eq!(landing.reached, BTreeSet::from([plugin.into()]));
        }
        Ok(())
    }

    /// A lock whose dependent `p` has a 7.x and an 8.x copy, each binding its own `leaf`.
    fn two_copies(seven: &str, seven_leaf: &str, eight: &str, eight_leaf: &str) -> String {
        formatdoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  a:
                    specifier: ^1.0.0
                    version: 1.0.0

            packages:

              leaf@{seven_leaf}:
                resolution: {{integrity: sha512-seven}}

              leaf@{eight_leaf}:
                resolution: {{integrity: sha512-eight}}

            snapshots:

              a@1.0.0: {{}}

              p@{seven}:
                dependencies:
                  leaf: {seven_leaf}

              p@{eight}:
                dependencies:
                  leaf: {eight_leaf}
        "}
    }

    /// A swap of two versions across the copies credits neither direction as a move, although the
    /// copies bind the same versions afterwards.
    #[test]
    fn swapped_versions_across_copies_credit_no_move() -> eyre::Result<()> {
        let ledger = ledger(
            &two_copies("7.29.12", "1.0.0", "8.0.10", "2.0.0"),
            &two_copies("7.29.13", "2.0.0", "8.1.0", "1.0.0"),
        )?;

        let landing = ledger.landing(&transitive("leaf", "1.0.0", "2.0.0"));
        assert!(!landing.replaced(), "{landing:?}");
        Ok(())
    }

    /// A requirement whose versions differ after the resolve pairs nothing, even when one version is
    /// on both sides, and the lock comparison lists the versions that left and arrived instead of
    /// claiming a move.
    #[test]
    fn a_requirement_whose_versions_changed_moves_nothing_in_the_lock() -> eyre::Result<()> {
        let before = two_copies("7.29.12", "1.0.0", "8.0.10", "2.0.0");
        let after = two_copies("7.29.13", "1.0.0", "8.1.0", "3.0.0");

        let landing = ledger(&before, &after)?.landing(&transitive("leaf", "2.0.0", "3.0.0"));
        assert!(!landing.replaced(), "{landing:?}");
        let compared = Pnpm::compare_lock(&before, &after, &FileImages::new())?;
        assert_eq!(compared.moves, []);
        let listed = |releases: &[LockRelease]| -> Vec<String> {
            releases
                .iter()
                .map(|release| {
                    assert!(release.moves.is_empty(), "{release:?}");
                    format!("{} {}", release.package.name, release.version)
                })
                .collect()
        };
        assert_eq!(
            listed(&compared.departed),
            ["leaf 2.0.0", "p 7.29.12", "p 8.0.10"]
        );
        assert_eq!(
            listed(&compared.arrived),
            ["leaf 3.0.0", "p 7.29.13", "p 8.1.0"]
        );
        Ok(())
    }

    /// An npm alias keeps its own slot, so one dependent binding a package twice, once through an
    /// alias, moves each binding on its own.
    #[test]
    fn an_alias_slot_is_its_own_edge() -> eyre::Result<()> {
        let lock = |target: &str| {
            formatdoc! {"
                    lockfileVersion: '9.0'

                    importers:

                      .:
                        dependencies:
                          p:
                            specifier: ^1.0.0
                            version: 1.0.0

                    packages:

                      p@1.0.0:
                        resolution: {{integrity: sha512-p}}

                      leaf@2.0.0:
                        resolution: {{integrity: sha512-two}}

                      leaf@{target}:
                        resolution: {{integrity: sha512-target}}

                    snapshots:

                      p@1.0.0:
                        dependencies:
                          leaf: 2.0.0
                          old-leaf: leaf@{target}
                "}
        };
        let ledger = ledger(&lock("1.0.0"), &lock("1.1.0"))?;

        assert!(
            ledger
                .landing(&transitive("leaf", "1.0.0", "1.1.0"))
                .replaced()
        );
        Ok(())
    }

    /// A lock that records no edge for a name gives its copies no evidence.
    #[test]
    fn a_name_without_edges_is_unrecorded() -> eyre::Result<()> {
        let lock = indoc! {"
            lockfileVersion: '9.0'

            importers:

              .:
                dependencies:
                  p:
                    specifier: ^1.0.0
                    version: 1.0.0

            packages:

              leaf@1.0.0:
                resolution: {integrity: sha512-leaf}
        "};
        let ledger = ledger(lock, lock)?;

        let landing = ledger.landing(&transitive("leaf", "1.0.0", "1.1.0"));
        assert!(
            !landing.replaced() && !landing.explains_hold(),
            "{landing:?}"
        );
        Ok(())
    }
}
