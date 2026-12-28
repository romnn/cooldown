//! Which copies pnpm can be asked to move, before a search sees them.

use super::edges::{self, CopyEdges};
use super::settings::Settings;
use super::{major_line_qualifier, resolved_version_lines};
use crate::lock::{BindingContext, CopyBinding, MemberIndex, NodeLock};
use crate::version;
use cooldown_core::{Change, CoreError, MemberRef, Plan, Result, SkipReason, Skipped};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

enum Request {
    Declaration,
    Temporary,
    Held(SkipReason, String),
}

pub(super) fn partition<L: NodeLock>(
    lock: &str,
    settings: &Settings,
    changes: &mut Vec<Change>,
    excluded: &[MemberRef],
) -> Result<Vec<Skipped>> {
    let excluded = excluded.iter().map(|member| member.path.clone()).collect();
    let members = L::member_sources_excluding(lock, &excluded);
    let managed = members.pnpm_declarations();
    let selectors = Selectors::read::<L>(Some(lock))?;
    let planned = edges::planned_targets(&*changes);
    let evidence = Evidence {
        settings,
        members: &members,
        declared: if excluded.is_empty() {
            HashSet::new()
        } else {
            L::member_sources(lock).declared_names()
        },
        managed,
        selectors,
        planned,
    };
    let mut held = Vec::new();
    changes.retain(|change| match evidence.request(change) {
        Request::Declaration | Request::Temporary => true,
        Request::Held(reason, detail) => {
            held.push(Skipped {
                change: change.clone(),
                reason,
                offending: None,
                detail: Some(detail),
            });
            false
        }
    });
    Ok(held)
}

struct Evidence<'a> {
    settings: &'a Settings,
    members: &'a MemberIndex,
    managed: BTreeMap<&'a str, (&'a str, &'a str)>,
    declared: HashSet<String>,
    selectors: Selectors,
    planned: edges::PlannedTargets,
}

impl Evidence<'_> {
    fn request(&self, change: &Change) -> Request {
        let name = &change.package.name;
        let from = change.from.as_str();
        let incoming = self.selectors.edges.incoming(change);
        if change.direct {
            if let Some(detail) = self.catalog(name, from) {
                return Request::Held(SkipReason::NotEligible, detail);
            }
        } else if let Some(&(owner, slot)) = self.managed.get(name.as_str()) {
            let path = crate::manifest::manifest_of_member(owner);
            return Request::Held(
                SkipReason::MultiVersionHeld,
                format!(
                    "importers declare {name} at another line through {slot} in {path}. A temporary override could also move that declaration"
                ),
            );
        }

        let settings = self.settings;
        let resolution = &settings.resolution;
        if let Some(overrides) = &resolution.overrides {
            for (key, value) in overrides {
                if version::exact_pin_version(value) == Some(from)
                    && self.governs(key, change, incoming)
                {
                    return Request::Held(
                        SkipReason::NotEligible,
                        format!(
                            "{} pins {name} to {from} through overrides[{key}]. Edit that entry to move it",
                            settings.overrides_file
                        ),
                    );
                }
            }
        }
        let patch = format!("{name}@{from}");
        if resolution.allow_unused_patches != Some(true)
            && resolution
                .patched_dependencies
                .as_ref()
                .is_some_and(|patches| patches.contains_key(&patch))
            && !incoming.is_empty()
            && incoming.iter().all(|edge| addressed(change, edge))
        {
            return Request::Held(
                SkipReason::NotEligible,
                format!(
                    "moving {patch} would leave patchedDependencies[{patch}] unused in {}. Update or remove that entry first",
                    settings.patches_file
                ),
            );
        }

        if change.direct {
            return Request::Declaration;
        }
        if let Some(lines) = self.selectors.multiple(name) {
            // A workspace manifest could match a parent selector by its own name
            // and version, which the lock does not record.
            let selectors = if self.declared.contains(name) {
                Err("an importer the run excludes declares it".to_owned())
            } else {
                self.selectors.edges.check_scope(change)
            };
            if let Err(blocker) = selectors {
                return Request::Held(
                    SkipReason::MultiVersionHeld,
                    format!(
                        "resolved at multiple versions across the graph ({}) and {blocker}, so no override moves the {from} copy alone",
                        lines.iter().cloned().collect::<Vec<_>>().join(", ")
                    ),
                );
            }
        } else if major_line_qualifier(from).is_none() {
            return Request::Held(
                SkipReason::NotEligible,
                format!("no safe override scope can be derived from {from}"),
            );
        }
        Request::Temporary
    }

    fn catalog(&self, name: &str, from: &str) -> Option<String> {
        // One catalog importer suffices. Pinning only the editable importers
        // would split this copy, even if a different line can move independently.
        for path in self.members.members_for(name, from) {
            if let Some(catalog) = self
                .members
                .entries_of(&path)
                .get(name)
                .and_then(|entry| entry.specifier.as_deref())
                .and_then(|specifier| specifier.strip_prefix("catalog:"))
            {
                let entry = if catalog.is_empty() || catalog == "default" {
                    if self.settings.named_default_catalog {
                        format!("catalogs.default.{name}")
                    } else {
                        format!("catalog.{name}")
                    }
                } else {
                    format!("catalogs.{catalog}.{name}")
                };
                return Some(format!(
                    "{name} is catalog-managed in {path}. Edit {entry} in pnpm-workspace.yaml to move it"
                ));
            }
        }
        None
    }

    fn governs(&self, key: &str, change: &Change, incoming: &[CopyBinding]) -> bool {
        let Some((parent, slot)) = key.rsplit_once('>') else {
            return key == change.package.name;
        };
        // A direct update can leave the parent's patched or overridden copy in place.
        // A moving parent can drop the requirement, so only a stationary edge proves a hold.
        !change.direct
            && incoming.iter().any(|edge| {
                let BindingContext::Package { name, version, .. } = &edge.context else {
                    return false;
                };
                slot == edge.slot
                    && !self.planned.contains_key(&(name.clone(), version.clone()))
                    && (parent == name
                        || parent
                            .strip_prefix(name)
                            .and_then(|suffix| suffix.strip_prefix('@'))
                            .is_some_and(|range| version::version_in_range(range, version)))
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

#[derive(Default)]
pub(crate) struct Selectors {
    lines: HashMap<String, BTreeSet<String>>,
    edges: CopyEdges,
}

impl Selectors {
    pub(super) fn read<L: NodeLock>(lock: Option<&str>) -> Result<Self> {
        let Some(lock) = lock else {
            return Ok(Self::default());
        };
        Ok(Self {
            lines: resolved_version_lines::<L>(lock)?,
            edges: CopyEdges::new(L::copy_bindings(lock)?),
        })
    }

    fn multiple(&self, name: &str) -> Option<&BTreeSet<String>> {
        self.lines.get(name).filter(|lines| lines.len() > 1)
    }

    // Only the active parent targets can widen a selector. A peer rejection
    // or a fallback can change those targets between rounds.
    pub(super) fn pins(&self, plan: &Plan) -> Result<Vec<(String, String)>> {
        let targets = edges::planned_targets(&plan.changes);
        let mut pins = BTreeSet::new();
        for change in plan.changes.iter().filter(|change| !change.direct) {
            let name = &change.package.name;
            let keys = if self.multiple(name).is_some() {
                self.edges.selectors(change, &targets)
            } else {
                let range = major_line_qualifier(change.from.as_str()).ok_or_else(|| {
                    CoreError::LockConflict(format!("cannot scope {name} to {}", change.from))
                })?;
                vec![format!("{name}@{range}")]
            };
            for key in keys {
                pins.insert((key, change.to.as_str().to_owned()));
            }
        }
        Ok(pins.into_iter().collect())
    }
}
