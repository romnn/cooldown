//! The lock bindings of the registry dependencies workspace members declare.
//!
//! A member's lock block lists one entry per block it binds, not which declaration binds it, so
//! a member with two entries of one crate, as renamed dependencies on two versions give it, has
//! requirements its entries alone cannot tell apart.
//! Its manifest can: each declaration's registry and requirement select one of those entries.

use super::{Bound, Requirement};
use crate::lockfile::{CRATES_IO_SOURCE, CargoLock, EntryIndex};
use crate::manifest;
use crate::version;
use camino::Utf8Path;
use cooldown_core::{GeneratedMembers, MemberRef};
use std::collections::{BTreeMap, BTreeSet};
use toml_edit::{DocumentMut, Item};

/// The binding in `lock` of every registry declaration of each member manifest in `manifests`,
/// keyed by its project-relative path; `workspace` is the root manifest, whose
/// `[workspace.dependencies]` an inherited declaration reads, and `index` resolves the lock's
/// entries.
///
/// A manifest's member is the only path block of its package name.
/// A declaration binds the one block among the member's entries of its package that comes from
/// its registry and satisfies its requirement, and nothing when no block or several do.
/// Its requirement is identified by the manifest, the dependency table and key, and the package
/// the key names, so a key renamed onto another package is another requirement.
/// A declaration of one of the `generated` members has no authored member.
pub(super) fn declared_bindings<'lock>(
    lock: &'lock CargoLock,
    index: &EntryIndex<'_>,
    manifests: &BTreeMap<&Utf8Path, &DocumentMut>,
    workspace: Option<&DocumentMut>,
    generated: &GeneratedMembers,
    unassigned: &mut BTreeSet<String>,
) -> Vec<(&'lock str, Requirement, Bound)> {
    let mut bindings = Vec::new();
    for (path, doc) in manifests {
        let Some(name) = doc
            .get("package")
            .and_then(Item::as_table_like)
            .and_then(|package| package.get("name"))
            .and_then(Item::as_str)
        else {
            continue;
        };
        let mut members = lock
            .package
            .iter()
            .filter(|package| package.name == name && package.source.is_none());
        let (Some(member), None) = (members.next(), members.next()) else {
            continue;
        };
        if member.id().is_none() {
            continue;
        }
        let authored = (!generated.contains(name)).then(|| MemberRef {
            name: name.to_owned(),
            path: path
                .parent()
                .filter(|dir| !dir.as_str().is_empty())
                .map_or_else(|| ".".to_owned(), |dir| dir.as_str().replace('\\', "/")),
        });
        let entries = index.entry_targets(member);
        for declaration in manifest::registry_declarations(doc, workspace) {
            let Some(candidates) = entries.get(declaration.package.as_str()) else {
                continue;
            };
            let mut selected = candidates.iter().filter(|candidate| {
                let source = candidate.source();
                let from_registry = if declaration.crates_io {
                    source == Some(CRATES_IO_SOURCE)
                } else {
                    source.is_some_and(|source| {
                        super::is_registry_source(source) && source != CRATES_IO_SOURCE
                    })
                };
                from_registry
                    && version::version_in_range(&declaration.requirement, &candidate.version)
            });
            let (Some(target), None) = (selected.next(), selected.next()) else {
                unassigned.insert(declaration.package);
                continue;
            };
            let requirement = Requirement::Declared {
                manifest: path.to_path_buf(),
                table: declaration.table,
                key: declaration.key,
                package: declaration.package,
            };
            bindings.push((
                member.name.as_str(),
                requirement,
                Bound {
                    target: target.clone(),
                    member: authored.clone(),
                },
            ));
        }
    }
    bindings
}
