//! Which copies pnpm can be asked to move, before a search sees them.

use super::edges::{PlannedTargets, Selectors};
use crate::lock::{self, BindingContext, CopyBinding, ImporterEntry, NodeLock};
use crate::version::{RangeMatch, exact_pin_version, range_match};
use camino::Utf8Path;
use cooldown_core::{Change, CoreError, MemberRef, Result, SkipReason, Skipped};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Locked {
    overrides: BTreeMap<String, Value>,
    pub patched_dependencies: BTreeMap<String, Value>,
    catalogs: BTreeMap<String, BTreeMap<String, Value>>,
    #[serde(skip)]
    authored: Authored,
}

struct Declaration<'a> {
    path: &'a str,
    slot: &'a str,
    entry: &'a ImporterEntry,
    excluded: bool,
}

impl Locked {
    pub(super) fn read(root: &Utf8Path, lock: &str) -> Result<Self> {
        let mut locked: Self = lock::parse_pnpm_yaml(lock)?;
        locked.authored = Authored::read(root)?;
        Ok(locked)
    }

    pub(super) fn partition<L: NodeLock>(
        &self,
        lock: &str,
        allow_unused: bool,
        changes: &mut Vec<Change>,
        excluded: &[MemberRef],
    ) -> Result<Vec<Skipped>> {
        // pnpm 9 and 10 omit manifest permissions from both the listing and the
        // lock. When either spelling appears there, only pnpm can settle the patch.
        let patch_required = !allow_unused
            && !["allowNonAppliedPatches", "allowUnusedPatches"]
                .iter()
                .any(|key| self.authored.manifest.get(key).is_some());
        let selectors = Selectors::read::<L>(Some(lock))?;
        let importers = lock::parse_pnpm_importer_entries(lock, &HashSet::new());
        let mut declarations = HashMap::<_, Vec<_>>::new();
        for (path, entries) in &importers {
            let excluded = excluded.iter().any(|member| member.path == *path);
            for (slot, entry) in entries {
                for name in std::iter::once(slot.as_str()).chain(lock::alias_target(&entry.version))
                {
                    declarations.entry(name).or_default().push(Declaration {
                        path,
                        slot,
                        entry,
                        excluded,
                    });
                }
            }
        }
        let mut held = Vec::new();
        changes.retain(|change| {
            let owners = declarations
                .get(change.package.name.as_str())
                .map_or(&[][..], Vec::as_slice);
            let Some(skip) = self.hold(change, owners, &selectors, patch_required) else {
                return true;
            };
            held.push(skip);
            false
        });
        Ok(held)
    }

    fn hold(
        &self,
        change: &Change,
        owners: &[Declaration<'_>],
        selectors: &Selectors,
        patch_required: bool,
    ) -> Option<Skipped> {
        let hold = |reason, detail| {
            Some(Skipped {
                change: change.clone(),
                reason,
                offending: None,
                detail: Some(detail),
            })
        };
        let name = &change.package.name;
        let from = change.from.as_str();
        let incoming = selectors.incoming(change);
        if change.direct {
            if let Some((catalog, reason)) = self.catalog(change, owners) {
                let default = self
                    .authored
                    .workspace
                    .get("catalog")
                    .and_then(|c| c.get(name));
                let entry = if catalog == "default" && default.is_some() {
                    format!("catalog.{name}")
                } else {
                    format!("catalogs.{catalog}.{name}")
                };
                let detail = if reason == SkipReason::DeclaredBoundHeld {
                    format!(
                        "{entry} in pnpm-workspace.yaml excludes {name}@{}",
                        change.to
                    )
                } else {
                    format!(
                        "{name} is catalog-managed. Edit {entry} in pnpm-workspace.yaml to move it"
                    )
                };
                return hold(reason, detail);
            }
        } else if let Some(owner) = owners
            .iter()
            .filter(|d| !d.excluded)
            .min_by_key(|d| (d.path, d.slot))
        {
            let path = crate::manifest::manifest_of_member(owner.path);
            return hold(
                SkipReason::MultiVersionHeld,
                format!(
                    "{path} declares {name} too, through {}. cooldown does not move an indirect copy of a declared package on its own",
                    owner.slot
                ),
            );
        }

        if let Some(entries) = self.pins(incoming, from) {
            return hold(
                SkipReason::NotEligible,
                format!("{entries} pins {name} to {from}. Edit the override to move it"),
            );
        }
        // A range can still admit another release, such as one on the current line.
        if let Some(entry) = self.bound(incoming, change) {
            return hold(
                SkipReason::DeclaredBoundHeld,
                format!("{entry} excludes {name}@{}", change.to),
            );
        }
        let patch = format!("{name}@{from}");
        // The lock cannot predict a new consumer of this patch arriving in the same resolve.
        if patch_required
            && let Some(record) = self.patched_dependencies.get(&patch)
            && !incoming.is_empty()
            && incoming.iter().all(|edge| addressed(change, edge))
            && let Some(entry) = self.authored.entry(
                "patchedDependencies",
                &patch,
                record.get("path").and_then(Value::as_str),
            )
        {
            return hold(
                SkipReason::NotEligible,
                format!(
                    "moving {patch} would leave {entry} unused. Update or remove that entry first"
                ),
            );
        }
        if change.direct {
            return None;
        }
        // A workspace manifest could match a parent selector by its own name
        // and version, which the lock does not record.
        let lines = selectors.multiple(name);
        let blocker = if lines.is_some() && !owners.is_empty() {
            "an importer the run excludes declares it".to_owned()
        } else {
            selectors.keys(change, &PlannedTargets::new()).err()?
        };
        let Some(lines) = lines else {
            return hold(SkipReason::NotEligible, blocker);
        };
        hold(
            SkipReason::MultiVersionHeld,
            format!(
                "resolved at multiple versions across the graph ({}) and {blocker}, so no override moves the {from} copy alone",
                lines.iter().cloned().collect::<Vec<_>>().join(", ")
            ),
        )
    }

    fn catalog<'a>(
        &self,
        change: &Change,
        owners: &[Declaration<'a>],
    ) -> Option<(&'a str, SkipReason)> {
        let name = &change.package.name;
        let sources: BTreeSet<_> = owners
            .iter()
            .filter(|d| !d.excluded && d.slot == name && d.entry.version == change.from.as_str())
            .map(|d| d.entry.specifier.as_deref()?.strip_prefix("catalog:"))
            .collect();
        let mixed = sources.contains(&None);
        let reason = if mixed {
            SkipReason::DeclaredBoundHeld
        } else {
            SkipReason::NotEligible
        };
        sources
            .into_iter()
            .flatten()
            .map(|key| if key.is_empty() { "default" } else { key })
            .find(|key| {
                let item = self.catalogs.get(*key).and_then(|map| map.get(name));
                let range = item
                    .filter(|v| {
                        v.get("version").and_then(Value::as_str) == Some(change.from.as_str())
                    })
                    .and_then(|v| v.get("specifier"))
                    .and_then(Value::as_str);
                !mixed
                    || range
                        .is_some_and(|r| range_match(r, change.to.as_str()) == RangeMatch::Excludes)
            })
            .map(|key| (key, reason))
    }

    // A parent selector takes precedence over a global one. If selectors overlap
    // and the lock cannot distinguish their effects, let pnpm decide.
    fn pins(&self, incoming: &[CopyBinding], from: &str) -> Option<String> {
        if self.overrides.is_empty() {
            return None;
        }
        let mut pins = BTreeSet::new();
        for edge in incoming {
            let child = format!(">{}", edge.slot);
            let qualified = format!("{}@", edge.slot);
            let scoped = format!(">{qualified}");
            let mut selected = None;
            for key in self.overrides.keys() {
                // The lock omits the request range needed to decide whether
                // a range-qualified child selector shadows the plain entry.
                if key.starts_with(&qualified) || key.contains(&scoped) {
                    return None;
                }
                let Some(parent) = key.strip_suffix(&child) else {
                    continue;
                };
                let BindingContext::Package { name, version, .. } = &edge.context else {
                    return None;
                };
                if parent != name {
                    let Some(range) = parent.strip_prefix(name).and_then(|s| s.strip_prefix('@'))
                    else {
                        continue;
                    };
                    match range_match(range, version) {
                        RangeMatch::Excludes => continue,
                        RangeMatch::Unknown => return None,
                        RangeMatch::Matches => {}
                    }
                }
                if selected.replace(key).is_some() {
                    return None;
                }
            }
            let key = selected.unwrap_or(&edge.slot);
            let value = self.overrides.get(key)?.as_str()?;
            if exact_pin_version(value) != Some(from) {
                return None;
            }
            pins.insert(self.authored.entry("overrides", key, Some(value))?);
        }
        (!pins.is_empty()).then(|| pins.into_iter().collect::<Vec<_>>().join(", "))
    }

    /// Where the override for the package of `change` alone is authored, if its range excludes
    /// the target in whatever resolve comes next.
    ///
    /// An override decides the next resolve, but the lock records the last one, and not which
    /// entry reached which dependent.
    /// So this chooses between no entries.
    /// It holds only when every authored list names the package in one entry, under the plain name
    /// of the package and with the locked range, and every dependent asks for the package by that
    /// name.
    /// pnpm then gives the range to each request for the package, whichever list it reads and
    /// whatever else the run moves.
    /// Every other override is left for pnpm to apply.
    fn bound(&self, incoming: &[CopyBinding], change: &Change) -> Option<String> {
        let name = change.package.name.as_str();
        // An entry in a list that this pnpm does not read never reaches the lock.
        let range = self.overrides.get(name)?.as_str()?;
        let mut authored = self.authored.override_lists();
        let alone = authored.all(|list| {
            list.get(name).and_then(Value::as_str) == Some(range)
                && list.keys().filter(|key| overridden(key) == name).count() == 1
        });
        let by_name = incoming.iter().all(|edge| edge.slot == name);
        // The locked version lies in the range wherever pnpm applied the entry to this copy.
        // pnpm drops a comparator that has a comma, which `range_match` would read as two.
        let excluded = !range.contains(',')
            && range_match(range, change.from.as_str()) == RangeMatch::Matches
            && range_match(range, change.to.as_str()) == RangeMatch::Excludes;
        if !(alone && by_name && excluded) {
            return None;
        }
        self.authored.entry("overrides", name, Some(range))
    }
}

/// Adds to each row of a trial that the settled `lock` has an override for its starting version.
///
/// The lock does not say which override pnpm applied to which dependent, so the row claims no more
/// than that.
pub(super) fn note_overrides(lock: &str, rows: &mut [Skipped]) {
    // A note is not worth failing a resolve that landed.
    let Ok(Locked { overrides, .. }) = lock::parse_pnpm_yaml(lock) else {
        return;
    };
    for row in rows {
        let (name, from) = (&row.change.package.name, row.change.from.as_str());
        let asks = overrides.iter().any(|(key, value)| {
            overridden(key) == name && value.as_str().and_then(exact_pin_version) == Some(from)
        });
        if asks && let Some(detail) = row.detail.take() {
            let note = format!("pnpm-lock.yaml has an override that asks for {name} {from}");
            row.detail = Some(format!("{detail}. {note}"));
        }
    }
}

/// The package that an override key such as `chalk@4>ansi-styles@4` is about.
///
/// As in pnpm, the first `>` that is no part of a range ends the parent.
fn overridden(key: &str) -> &str {
    let child = key.match_indices('>').find_map(|(at, _)| {
        let parent = key.get(..at)?;
        if parent.is_empty() || parent.ends_with([' ', '|', '@']) {
            return None;
        }
        key.get(at + 1..)
    });
    let child = child.unwrap_or(key);
    // A scope starts with an `@` of its own.
    let range = child.match_indices('@').find(|(at, _)| *at > 0);
    range.and_then(|(at, _)| child.get(..at)).unwrap_or(child)
}

#[derive(Default)]
struct Authored {
    workspace: Value,
    manifest: Value,
    /// The `resolutions` of `package.json`, which pnpm 9 and 10 read as overrides.
    resolutions: Value,
}

impl Authored {
    /// Every list of overrides that some version of pnpm reads.
    ///
    /// pnpm 9 reads those of `package.json` and pnpm 11 that of `pnpm-workspace.yaml`.
    /// pnpm 10 reads all of them, and lets a list of `package.json` replace the other one whole.
    fn override_lists(&self) -> impl Iterator<Item = &serde_json::Map<String, Value>> {
        [
            self.workspace.get("overrides"),
            self.manifest.get("overrides"),
            Some(&self.resolutions),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    }

    fn entry(&self, section: &str, key: &str, value: Option<&str>) -> Option<String> {
        let workspace = self.workspace.get(section).and_then(|map| map.get(key));
        let manifest = self.manifest.get(section).and_then(|map| map.get(key));
        // pnpm expands $ references in the lock. Editing the declaration
        // can change the expansion even when today's value is exact.
        if section == "overrides"
            && [workspace, manifest]
                .into_iter()
                .flatten()
                .any(|v| v.as_str().is_some_and(|s| s.starts_with('$')))
        {
            return None;
        }
        let matches = |entry: Option<&Value>| entry.is_some_and(|e| value.is_none_or(|v| e == v));
        let yaml = format!("pnpm-workspace.yaml {section}[{key}]");
        let json = format!("package.json pnpm.{section}[{key}]");
        match (matches(workspace), matches(manifest)) {
            (false, true) => Some(json),
            (true, false) => Some(yaml),
            (true, true) => Some(format!("{yaml} or {json}")),
            (false, false) => None,
        }
    }

    fn read(root: &Utf8Path) -> Result<Self> {
        let path = root.join("pnpm-workspace.yaml");
        let workspace = if path.try_exists()? {
            serde_saphyr::from_str(&std::fs::read_to_string(&path)?)
                .map_err(|e| CoreError::Parse(format!("{path}: {e}")))?
        } else {
            Value::Null
        };
        let mut package =
            crate::manifest::read_manifest(&root.join("package.json"))?.unwrap_or_default();
        let mut field = |name| package.get_mut(name).map(Value::take).unwrap_or_default();
        Ok(Self {
            workspace,
            manifest: field("pnpm"),
            resolutions: field("resolutions"),
        })
    }
}

// A patch belongs to a release across all peer contexts. An excluded importer,
// an alias or a transitive consumer of a direct dependency can still use it.
fn addressed(change: &Change, edge: &CopyBinding) -> bool {
    edge.slot == change.package.name
        && match &edge.context {
            BindingContext::Package { .. } => !change.direct,
            BindingContext::Importer(path) => {
                change.direct && change.members.iter().any(|member| member.path == *path)
            }
        }
}
