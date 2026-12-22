//! Per-copy accounting of a pnpm resolve from the exact bindings both locks prove.
//!
//! A name can resolve to several copies, each bound by its own incoming edges.
//! Each copy is judged by the continuations of the requirements that bound it, the same ones the
//! lock comparison reports as moves.

use super::continuations::{Continuations, Outcome};
use super::{
    Holder, Image, ParsedLock, Record, Requirement, split_snapshot_key, strip_pnpm_peer_suffixes,
};
use cooldown_core::{Change, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// The most dependents a report detail names before it summarizes the rest.
const NAMED_DEPENDENTS: usize = 3;

fn snapshot_package(holder: &Holder) -> Option<(&str, &str)> {
    let Holder::Snapshot(key) = holder else {
        return None;
    };
    split_snapshot_key(strip_pnpm_peer_suffixes(key))
}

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

/// A package name and declared dependency key under which a requirement whose holder no record
/// provably continues may have gone on. It explains uncertainty and proves no continuation.
#[derive(PartialEq, Eq, Hash)]
struct PackageSlot<'image> {
    holder: &'image str,
    key: &'image str,
}

impl<'image> PackageSlot<'image> {
    fn of(requirement: &'image Requirement) -> Option<Self> {
        let (holder, _) = snapshot_package(&requirement.holder)?;
        Some(Self {
            holder,
            key: &requirement.key,
        })
    }
}

/// Where one edge that bound a copy before the resolve went.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fate {
    /// The edge binds this version after the resolve, the copy's own version when it stayed.
    Bound(String),
    /// The dependent no longer requires the name.
    Dropped,
    /// Neither lock proves where the requirement continued.
    Unpaired,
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
        for (requirement, target) in &after.bindings {
            if let Some(target) = target {
                ledger
                    .binders_after
                    .entry((target.name.clone(), target.version.clone()))
                    .or_default()
                    .insert(label(&requirement.holder));
            }
        }
        for target in before.bindings.values().flatten() {
            ledger
                .bound_before
                .insert((target.name.clone(), target.version.clone()));
        }

        let Continuations { proven, unproven } = Continuations::of(before, after);
        let mut accounted_for = BTreeSet::new();
        for continuation in &proven {
            if let Outcome::Listed(requirement, _) = continuation.outcome {
                accounted_for.insert(requirement);
            }
            let Some(target) = continuation.from else {
                continue;
            };
            let fate = match continuation.outcome {
                Outcome::Listed(_, Some(to)) if target.same_package(to) => {
                    Fate::Bound(to.version.clone())
                }
                Outcome::Listed(_, Some(to)) if target.name != to.name => Fate::Dropped,
                Outcome::Dropped => Fate::Dropped,
                Outcome::Listed(..) | Outcome::Ambiguous => Fate::Unpaired,
            };
            // A bound edge is named by the record that holds it now, an unpaired one by the record
            // whose requirement the lock does not pair.
            let holder = match &fate {
                Fate::Bound(_) => continuation.successor,
                Fate::Dropped | Fate::Unpaired => &continuation.requirement.holder,
            };
            ledger.record(holder, target, fate);
        }

        // Only a requirement no proven one went on as can be where an unproven one went.
        let mut unmatched: HashMap<_, BTreeSet<_>> = HashMap::new();
        for (requirement, target) in &after.bindings {
            if !accounted_for.contains(requirement)
                && let Some(slot) = PackageSlot::of(requirement)
            {
                unmatched
                    .entry(slot)
                    .or_default()
                    .insert(target.as_ref().map(|target| target.name.as_str()));
            }
        }
        for (requirement, target) in unproven {
            let Some(target) = target else {
                continue;
            };
            let fate = if PackageSlot::of(requirement)
                .and_then(|slot| unmatched.get(&slot))
                .is_some_and(|names| {
                    names.contains(&None) || names.contains(&Some(target.name.as_str()))
                }) {
                Fate::Unpaired
            } else {
                Fate::Dropped
            };
            ledger.record(&requirement.holder, target, fate);
        }
        ledger
    }

    fn record(&mut self, holder: &Holder, target: &Record, fate: Fate) {
        self.fates.push(EdgeFate {
            dependent: snapshot_package(holder).map(|(name, _)| name.to_owned()),
            holder: label(holder),
            name: target.name.clone(),
            from: target.version.clone(),
            fate,
        });
    }

    /// What the resolve did to the copy `change` moves, judged by every edge that bound it.
    pub(crate) fn landing(&self, change: &Change) -> CopyLanding {
        let name = change.package.name.as_str();
        let (from, to) = (change.from.as_str(), change.to.as_str());
        let mut landing = CopyLanding::default();
        for edge in self
            .fates
            .iter()
            .filter(|edge| edge.name == name && edge.from == from)
        {
            landing.recorded = true;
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
                Fate::Dropped => {}
                Fate::Unpaired => {
                    landing.unpaired.insert(edge.holder.clone());
                }
            }
        }
        if !self
            .bound_before
            .contains(&(name.to_string(), to.to_string()))
        {
            landing.added_by = self
                .binders_after
                .get(&(name.to_string(), to.to_string()))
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
}

impl CopyLanding {
    /// Whether the copy was replaced: some edge moved to exactly the target, and every other edge
    /// either did too or no longer requires the name.
    pub(crate) fn replaced(&self) -> bool {
        !self.reached.is_empty() && self.behind.is_empty() && self.unpaired.is_empty()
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

    /// A holder that changed its key keeps no requirement without a proof of the record it became:
    /// the importer still binds `p` 1.0.0, so nothing shows that `p` 1.1.0 took its place.
    #[test]
    fn a_holder_nothing_proves_to_have_moved_leaves_its_requirement_unpaired() -> eyre::Result<()> {
        let before = shared_copy("1.0.0", "1.0.0");
        let after = shared_copy("1.2.0", "1.2.0").replace("p@1.0.0", "p@1.1.0");
        let landing = ledger(&before, &after)?.landing(&transitive("leaf", "1.0.0", "1.2.0"));
        assert!(!landing.replaced(), "{landing:?}");
        assert_eq!(landing.unpaired, BTreeSet::from(["p@1.0.0".into()]));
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
            after.replace("sha512-p", "sha512-other"),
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

    /// The surviving snapshot owns its declaration even while verification of its target fails.
    #[test]
    fn an_unknown_target_cannot_take_a_deleted_peer_contexts_edge() -> eyre::Result<()> {
        let before = shared_copy("1.2.0", "1.0.0");
        let before = formatdoc! {"
            {before}
              p@1.0.0(peer@1.0.0):
                dependencies:
                  leaf: 1.0.0
        "};
        let after =
            shared_copy("1.2.0", "1.1.0").replacen("leaf: 1.2.0", "leaf: 1.2.0(missing@1.0.0)", 1);
        let ledger = ledger(&before, &after)?;

        assert!(
            ledger
                .landing(&transitive("leaf", "1.0.0", "1.1.0"))
                .replaced()
        );
        assert_eq!(
            ledger
                .landing(&transitive("leaf", "1.2.0", "1.1.0"))
                .unpaired,
            BTreeSet::from(["p@1.0.0".into()])
        );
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

        for (from, to) in [("1.0.0", "1.1.0"), ("1.1.0", "1.2.0")] {
            assert!(ledger.landing(&transitive("leaf", from, to)).replaced());
        }
        assert!(
            !ledger
                .landing(&transitive("leaf", "1.0.0", "1.2.0"))
                .replaced()
        );
        Ok(())
    }

    /// A snapshot whose peer context changes holds a different requirement in the next lock.
    #[test]
    fn rewritten_peer_contexts_leave_requirements_unpaired() -> eyre::Result<()> {
        let lock = |old: &str, new: &str| {
            formatdoc! {"
                lockfileVersion: '9.0'

                importers:

                  .:
                    dependencies:
                      host:
                        specifier: ^1.0.0
                        version: 1.0.0

                packages:

                  plugin@7.1.0:
                    resolution: {{integrity: sha512-p}}

                  plugin@7.2.0:
                    resolution: {{integrity: sha512-q}}

                  core@{old}:
                    resolution: {{integrity: sha512-old}}

                  core@{new}:
                    resolution: {{integrity: sha512-new}}

                snapshots:

                  plugin@7.1.0(core@{new}):
                    dependencies:
                      core: {new}

                  plugin@7.2.0(core@{old}):
                    dependencies:
                      core: {old}
            "}
        };
        let ledger = ledger(&lock("7.29.7", "8.0.9"), &lock("7.29.8", "8.0.10"))?;

        for (from, to) in [("7.29.7", "7.29.8"), ("8.0.9", "8.0.10")] {
            let landing = ledger.landing(&transitive("core", from, to));
            assert!(!landing.replaced(), "{landing:?}");
            assert!(landing.explains_hold(), "{landing:?}");
        }
        Ok(())
    }

    /// `a` stops requiring `leaf`, and the two peer contexts of `p`, binding `leaf` 1.0.0 and
    /// 1.1.0, are both rewritten to bind 1.0.1 and 1.1.1.
    pub(crate) const UNPAIRED_BEFORE: &str = indoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              a:
                specifier: ^1.0.0
                version: 1.0.0

        packages:

          a@1.0.0:
            resolution: {integrity: sha512-a}

        snapshots:

          a@1.0.0:
            dependencies:
              leaf: 1.3.0

          p@1.0.0(peer@1.0.0):
            dependencies:
              leaf: 1.0.0

          p@1.0.0(peer@2.0.0):
            dependencies:
              leaf: 1.1.0
    "};

    pub(crate) const UNPAIRED_AFTER: &str = indoc! {"
        lockfileVersion: '9.0'

        importers:

          .:
            dependencies:
              a:
                specifier: ^1.0.0
                version: 1.1.0

        packages:

          a@1.1.0:
            resolution: {integrity: sha512-f}

        snapshots:

          a@1.1.0: {}

          p@1.0.0(peer@1.0.1):
            dependencies:
              leaf: 1.0.1

          p@1.0.0(peer@2.0.1):
            dependencies:
              leaf: 1.1.1
    "};

    /// A dependent whose rewritten records bind several versions on each side pairs no old version
    /// with a new one, so it credits nothing.
    /// An edge whose dependent stopped requiring the name is dropped, not moved.
    #[test]
    fn rewritten_records_with_several_versions_pair_nothing() -> eyre::Result<()> {
        let ledger = ledger(UNPAIRED_BEFORE, UNPAIRED_AFTER)?;

        let unpaired = ledger.landing(&transitive("leaf", "1.0.0", "1.0.1"));
        assert!(!unpaired.replaced(), "{unpaired:?}");
        assert!(unpaired.explains_hold(), "{unpaired:?}");
        let dropped = ledger.landing(&transitive("leaf", "1.3.0", "1.4.0"));
        assert!(!dropped.replaced(), "{dropped:?}");
        assert!(!dropped.explains_hold(), "{dropped:?}");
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
