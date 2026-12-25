//! Format-preserving version-constraint rewrites for Cargo manifests.
//!
//! `cargo update --precise` can only move the lock *within* a manifest's existing requirement, so a
//! cross-major bump (past a caret range) or any move outside the declared constraint needs the
//! `Cargo.toml` itself rewritten. This module finds every manifest entry that declares a crate's
//! requirement — a member's `[dependencies]`/`[dev-dependencies]`/`[build-dependencies]` entries
//! (and the `[target.<cfg>.*]` variants), or, when the member inherits with `workspace = true`, the
//! root `[workspace.dependencies]` entry — and rewrites just those requirements via `toml_edit`,
//! leaving comments, key order, and every other field of each entry untouched.
//! An entry declares the crate its `package` names, whatever its key, and [`registry_declarations`]
//! is the one place that reads this.

use crate::version;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{CoreError, MemberRef, RewriteMode};
use cooldown_toml_util::{parse_document, replace_value};
use std::collections::{BTreeMap, BTreeSet};
use toml_edit::{DocumentMut, Item, TableLike};

/// The manifests a single rewrite touched, relative to the workspace root — used to journal the
/// write set for rollback and to tell the caller whether anything was actually editable.
#[derive(Debug, Default)]
pub struct ManifestRewrite {
    /// Project-root-relative paths of the manifests that were modified.
    pub modified: Vec<Utf8PathBuf>,
}

/// Widen the crates.io requirements on `crate_name` that bind the moving version `from`, so they
/// admit `target`, across every member manifest that declares one, redirecting an inherited
/// (`workspace = true`) entry to the root `[workspace.dependencies]`.
/// Without `members`, the root manifest is the one that declares it.
///
/// Every section and key is visited, since a member can declare one crate several times: `toml` 1
/// in `[dependencies]` beside `toml` 0.5 in `[build-dependencies]`, or two majors side by side, one
/// of them renamed with `package`.
/// An entry that excludes `from` binds another copy, which this move leaves where it is.
///
/// Under [`RewriteMode::Auto`], a requirement that already admits `target` is left as written: the
/// default mode preserves in-range constraints, and raising such a floor would only demand a newer
/// version from every other project that resolves this manifest.
/// [`RewriteMode::Always`] normalizes every requirement to the target.
///
/// Returns the manifest paths whose contents changed. An empty result means either no requirement
/// binds `from` or every one already admits the target (under `Auto`) or has the normalized target
/// constraint (under `Always`), so the caller should not re-lock.
///
/// # Errors
///
/// Returns a [`CoreError`] if a manifest exists but cannot be read, parsed, or written back.
#[cfg(test)]
pub fn widen_constraint(
    root: &Utf8Path,
    members: &[MemberRef],
    crate_name: &str,
    from: &str,
    target: &str,
    mode: RewriteMode,
) -> Result<ManifestRewrite, CoreError> {
    widen_constraint_checked(
        root,
        members,
        crate_name,
        from,
        target,
        mode,
        write_to(root),
    )
}

/// [`widen_constraint`], handing each rewritten manifest to `write` as its project-relative path
/// and new text instead of writing it.
pub(crate) fn widen_constraint_checked(
    root: &Utf8Path,
    members: &[MemberRef],
    crate_name: &str,
    from: &str,
    target: &str,
    mode: RewriteMode,
    mut write: impl FnMut(&Utf8Path, &str) -> Result<(), CoreError>,
) -> Result<ManifestRewrite, CoreError> {
    let root_manifest = member_manifest_rel(".");
    let mut declaring: BTreeSet<Utf8PathBuf> = members
        .iter()
        .map(|member| member_manifest_rel(&member.path))
        .collect();
    if declaring.is_empty() {
        declaring.insert(root_manifest.clone());
    }
    let mut docs: BTreeMap<Utf8PathBuf, DocumentMut> = BTreeMap::new();
    for manifest in declaring.iter().chain([&root_manifest]) {
        if let Some(doc) = parse_document(&root.join(manifest))? {
            docs.insert(manifest.clone(), doc);
        }
    }

    // Several members can inherit one workspace entry, so each entry is located before any is
    // rewritten and stops binding `from`.
    let mut entries: BTreeSet<EntryPath> = BTreeSet::new();
    for manifest in &declaring {
        let Some(doc) = docs.get(manifest) else {
            continue;
        };
        for declaration in registry_declarations(doc, docs.get(&root_manifest)) {
            if !declaration.declares_crate(crate_name)
                || !version::version_in_range(&declaration.requirement, from)
            {
                continue;
            }
            entries.insert(if declaration.inherited {
                EntryPath {
                    manifest: root_manifest.clone(),
                    table: workspace_dependencies(),
                    key: declaration.key,
                }
            } else {
                EntryPath {
                    manifest: manifest.clone(),
                    table: declaration.table,
                    key: declaration.key,
                }
            });
        }
    }

    let mut modified: BTreeSet<Utf8PathBuf> = BTreeSet::new();
    for EntryPath {
        manifest,
        table,
        key,
    } in entries
    {
        let rewritten = docs
            .get_mut(&manifest)
            .and_then(|doc| navigate_mut(doc, &table))
            .and_then(|table| table.get_mut(&key))
            .is_some_and(|item| rewrite_dep_item(item, target, mode));
        if rewritten {
            modified.insert(manifest);
        }
    }
    let mut rewrite = ManifestRewrite::default();
    for (manifest, doc) in &docs {
        if modified.contains(manifest) {
            write(manifest, &doc.to_string())?;
            rewrite.modified.push(manifest.clone());
        }
    }
    Ok(rewrite)
}

/// Where one dependency entry sits.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct EntryPath {
    /// The project-relative path of its manifest.
    manifest: Utf8PathBuf,
    /// The dotted key path of its dependency table.
    table: Vec<String>,
    /// Its key in that table.
    key: String,
}

/// Make the generated members' projections of `crate_name` follow a lock move from `from` to
/// `target`: in every dependency section of each manifest in `generated`, the entries that declare
/// the crate — under its own key or renamed with `package = "…"` — and whose requirement admits
/// `from` but not `target` are made to project `target` instead; everything else is left as
/// written.
///
/// A generated manifest carries one entry per compatibility line of a crate (`syn = "1"` beside
/// `syn-<hash> = { package = "syn", version = "2" }`), so the entry admitting the version that
/// moves *is* the projection of the moving node, and its siblings project nodes that stay. Nothing
/// here originates a move: the caller only follows a change some authored declaration drives, so
/// that cargo never sees the generated requirement demand a version the lock no longer carries
/// (which would resolve a second copy or fail outright).
///
/// Following is what a generator does when it recomputes the projection. When no other entry
/// projects the target line, the entry's requirement is bumped to admit `target`, with its
/// features and other fields kept verbatim — a feature the target no longer has is then cargo's
/// rejection of this change, which the caller reports like any other resolver rejection. When a
/// differently-keyed entry already projects the target line (the hash-aliased sibling for the
/// major the crate is moving *to*), a bumped entry would resolve to the very node its sibling
/// resolves to, and cargo refuses a crate that depends on one package "multiple times with
/// different names" — across every dependency section. So a sibling in the *same* section takes
/// over and the moving entry is removed, while a sibling in another section only lends its key:
/// the moving entry is renamed to it and bumped in place, keeping its own section's feature
/// contribution, since a `[dependencies]` line and a `[build-dependencies]` line are unified in
/// different contexts under resolver 2. An entry under the same key in another section is the
/// same name and simply follows too. Only crates.io entries take part: a `git`, `path`, or
/// `registry` entry of the same package name is a different source, which no crates.io move
/// touches.
///
/// Returns the manifests whose contents changed, like [`widen_constraint`].
///
/// # Errors
///
/// Returns a [`CoreError`] if a manifest exists but cannot be read, parsed, or written back.
#[cfg(test)]
pub fn follow_constraint(
    root: &Utf8Path,
    generated: &[MemberRef],
    crate_name: &str,
    from: &str,
    target: &str,
) -> Result<ManifestRewrite, CoreError> {
    follow_constraint_checked(root, generated, crate_name, from, target, write_to(root))
}

/// [`follow_constraint`], handing each rewritten manifest to `write` as its project-relative path
/// and new text instead of writing it.
pub(crate) fn follow_constraint_checked(
    root: &Utf8Path,
    generated: &[MemberRef],
    crate_name: &str,
    from: &str,
    target: &str,
    mut write: impl FnMut(&Utf8Path, &str) -> Result<(), CoreError>,
) -> Result<ManifestRewrite, CoreError> {
    let mut rewrite = ManifestRewrite::default();
    let mut seen: BTreeSet<Utf8PathBuf> = BTreeSet::new();
    for member in generated {
        let rel = member_manifest_rel(&member.path);
        if !seen.insert(rel.clone()) {
            continue;
        }
        let abs = root.join(&rel);
        let Some(mut doc) = parse_document(&abs)? else {
            continue;
        };
        if follow_document(&mut doc, crate_name, from, target) {
            write(&rel, &doc.to_string())?;
            rewrite.modified.push(rel);
        }
    }
    Ok(rewrite)
}

/// A writer for the `*_checked` rewrites that writes each manifest under `root` as it is.
#[cfg(test)]
pub(crate) fn write_to(root: &Utf8Path) -> impl FnMut(&Utf8Path, &str) -> Result<(), CoreError> {
    move |rel, text| {
        let path = root.join(rel);
        std::fs::write(&path, text).map_err(|err| CoreError::Filesystem(format!("{path}: {err}")))
    }
}

/// How one moving entry follows, decided against its siblings (see [`follow_constraint`]).
enum Follow {
    /// No other entry projects the target line: bump the requirement in place.
    Bump,
    /// A same-section sibling already projects it: that entry takes over.
    Remove,
    /// Only a sibling in another section projects it: take that sibling's key, then bump.
    RenameTo(String),
}

/// Applies [`follow_constraint`]'s edits to one manifest document; `true` when it changed.
fn follow_document(doc: &mut DocumentMut, crate_name: &str, from: &str, target: &str) -> bool {
    // An inherited entry's requirement is the workspace's, so it projects nothing of its own.
    let entries: Vec<RegistryDeclaration> = registry_declarations(doc, None)
        .into_iter()
        .filter(|declaration| declaration.declares_crate(crate_name))
        .collect();
    let admits = |entry: &RegistryDeclaration, version: &str| {
        crate::version::version_in_range(&entry.requirement, version)
    };
    let mut edited = false;
    for entry in &entries {
        if !admits(entry, from) || admits(entry, target) {
            continue;
        }
        let siblings = entries
            .iter()
            .filter(|other| other.key != entry.key && admits(other, target));
        let follow = match siblings.min_by_key(|other| other.table != entry.table) {
            None => Follow::Bump,
            Some(sibling) if sibling.table == entry.table => Follow::Remove,
            Some(sibling) => Follow::RenameTo(sibling.key.clone()),
        };
        let Some(table) = navigate_mut(doc, &entry.table) else {
            continue;
        };
        match follow {
            // The entry does not admit the target, so either mode bumps it alike.
            Follow::Bump => {
                if let Some(item) = table.get_mut(&entry.key) {
                    edited |= rewrite_dep_item(item, target, RewriteMode::Always);
                }
            }
            Follow::Remove => edited |= table.remove(&entry.key).is_some(),
            Follow::RenameTo(key) => {
                if let Some(mut item) = table.remove(&entry.key) {
                    // Under a key that is not the crate's name, cargo requests the package the
                    // key spells unless `package` says otherwise: a plain `syn = "1"` renamed
                    // must become `syn-new = { package = "syn", … }`, never a request for a
                    // registry crate called `syn-new`.
                    name_package(&mut item, crate_name);
                    rewrite_dep_item(&mut item, target, RewriteMode::Always);
                    table.insert(&key, item);
                    edited = true;
                }
            }
        }
    }
    edited
}

/// Makes a dependency entry name its package explicitly (`package = "<crate_name>"`), turning a
/// bare requirement into an inline table first, so the entry keeps requesting the same crate
/// whatever key it sits under.
fn name_package(item: &mut Item, crate_name: &str) {
    if let Some(requirement) = item.as_str().map(str::to_owned) {
        let mut table = toml_edit::InlineTable::new();
        table.insert("version", toml_edit::Value::from(requirement));
        replace_value(item, table);
    }
    if let Some(table) = item.as_table_like_mut()
        && table.get("package").is_none()
    {
        table.insert("package", toml_edit::value(crate_name));
    }
    // An insertion into an inline table inherits the previous value's trailing decor; re-space
    // the table so the entry reads as a generator would write it.
    if let Some(inline) = item.as_inline_table_mut() {
        inline.fmt();
    }
}

/// One dependency a manifest declares from a registry with a version requirement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegistryDeclaration {
    /// The dotted key path of the dependency table listing it, such as
    /// `["target", "cfg(windows)", "dev-dependencies"]`.
    pub(crate) table: Vec<String>,
    /// Its key in that table, the name the declaring crate uses for it.
    pub(crate) key: String,
    /// The package it declares, its `package = "…"` rename target or else its key.
    pub(crate) package: String,
    /// Its version requirement.
    pub(crate) requirement: String,
    /// Whether it resolves from crates.io rather than an alternative registry.
    pub(crate) crates_io: bool,
    /// Whether it inherits the `[workspace.dependencies]` entry of its key, which then holds the
    /// requirement.
    pub(crate) inherited: bool,
}

impl RegistryDeclaration {
    /// Whether it declares the crates.io crate `name`.
    fn declares_crate(&self, name: &str) -> bool {
        self.crates_io && self.package == name
    }
}

/// Every dependency `doc` declares from a registry with a version requirement.
///
/// An inherited entry (`workspace = true`) declares what `workspace`'s
/// `[workspace.dependencies]` entry of its key does, and nothing without that entry.
/// A `git` or `path` entry is no registry declaration.
pub(crate) fn registry_declarations(
    doc: &DocumentMut,
    workspace: Option<&DocumentMut>,
) -> Vec<RegistryDeclaration> {
    let inherited_table =
        workspace.and_then(|workspace| navigate(workspace, &workspace_dependencies()));
    let mut declarations = Vec::new();
    for table in dependency_section_paths(doc) {
        let Some(entries) = navigate(doc, &table) else {
            continue;
        };
        for (key, item) in entries.iter() {
            let inherits = item
                .as_table_like()
                .and_then(|entry| entry.get("workspace"))
                .and_then(Item::as_bool)
                == Some(true);
            let declared = if inherits {
                match inherited_table.and_then(|inherited| inherited.get(key)) {
                    Some(inherited) => inherited,
                    None => continue,
                }
            } else {
                item
            };
            let source = |field: &str| {
                declared
                    .as_table_like()
                    .is_some_and(|entry| entry.get(field).is_some())
            };
            if source("git") || source("path") {
                continue;
            }
            let Some(requirement) = declared_requirement(declared) else {
                continue;
            };
            declarations.push(RegistryDeclaration {
                table: table.clone(),
                key: key.to_owned(),
                package: declared_package(key, declared).to_owned(),
                requirement,
                crates_io: is_crates_io_entry(declared),
                inherited: inherits,
            });
        }
    }
    declarations
}

/// The key path of the table an inherited entry reads.
fn workspace_dependencies() -> Vec<String> {
    vec!["workspace".to_owned(), "dependencies".to_owned()]
}

/// Whether a dependency entry resolves from crates.io: a bare requirement, or a table naming no
/// other source.
fn is_crates_io_entry(item: &Item) -> bool {
    item.as_table_like().is_none_or(|table| {
        ["git", "path", "registry-index"]
            .iter()
            .all(|source| table.get(source).is_none())
            && table
                .get("registry")
                .is_none_or(|registry| registry.as_str() == Some("crates-io"))
    })
}

/// The package a dependency entry declares: its `package = "…"` rename target, else its key.
fn declared_package<'entry>(key: &'entry str, item: &'entry Item) -> &'entry str {
    item.as_table_like()
        .and_then(|table| table.get("package"))
        .and_then(Item::as_str)
        .unwrap_or(key)
}

/// A dependency entry's own version requirement: the bare string, or the table's `version`
/// field. `None` for an inherited (`workspace = true`), path, or git entry, which the generated
/// manifest does not own the requirement of.
fn declared_requirement(item: &Item) -> Option<String> {
    if let Some(requirement) = item.as_str() {
        return Some(requirement.to_string());
    }
    let table = item.as_table_like()?;
    if table.get("workspace").and_then(Item::as_bool) == Some(true) {
        return None;
    }
    table
        .get("version")
        .and_then(Item::as_str)
        .map(str::to_string)
}

/// The project-root-relative path of a member's `Cargo.toml` (`.` is the root crate).
pub(crate) fn member_manifest_rel(member_path: &str) -> Utf8PathBuf {
    if member_path.is_empty() || member_path == "." {
        Utf8PathBuf::from("Cargo.toml")
    } else {
        // Not `Utf8Path::join`, which spells the native separator: this path is reported (a
        // diagnostic's `path`, the regeneration note), and `/` separates on Windows as well.
        Utf8PathBuf::from(format!("{member_path}/Cargo.toml"))
    }
}

/// The dotted key paths of every dependency table in a manifest, including per-target sections.
fn dependency_section_paths(doc: &DocumentMut) -> Vec<Vec<String>> {
    let kinds = ["dependencies", "dev-dependencies", "build-dependencies"];
    let mut paths: Vec<Vec<String>> = kinds.iter().map(|kind| vec![(*kind).to_string()]).collect();
    if let Some(target) = doc.get("target").and_then(Item::as_table_like) {
        for (cfg, _) in target.iter() {
            for kind in kinds {
                paths.push(vec![
                    "target".to_string(),
                    cfg.to_string(),
                    kind.to_string(),
                ]);
            }
        }
    }
    paths
}

/// Rewrites the requirement of one dependency entry, the bare string (`dep = "1"`) or a table's
/// `version` field, preserving every other field, and returns whether it changed.
fn rewrite_dep_item(item: &mut Item, target: &str, mode: RewriteMode) -> bool {
    let requirement = if item.is_str() {
        item
    } else {
        let Some(version) = item
            .as_table_like_mut()
            .and_then(|table| table.get_mut("version"))
        else {
            return false;
        };
        version
    };
    let Some(widened) = requirement
        .as_str()
        .and_then(|req| widened_req(req, target, mode))
    else {
        return false;
    };
    replace_value(requirement, widened);
    true
}

/// The requirement that replaces `req` so it admits `target` under `mode`, or `None` when `req`
/// stays as written.
fn widened_req(req: &str, target: &str, mode: RewriteMode) -> Option<String> {
    if matches!(mode, RewriteMode::Auto) && version::version_in_range(req, target) {
        return None;
    }
    let bumped = bump_req(req, target);
    (bumped != req).then_some(bumped)
}

/// Descend `path` into a table-like node, or `None` if any segment is missing or not a table.
fn navigate<'doc>(doc: &'doc DocumentMut, path: &[String]) -> Option<&'doc dyn TableLike> {
    let mut table: &dyn TableLike = doc.as_table();
    for key in path {
        table = table.get(key)?.as_table_like()?;
    }
    Some(table)
}

/// Descend `path` into a mutable table-like node, or `None` if any segment is missing or not a table.
fn navigate_mut<'doc>(
    doc: &'doc mut DocumentMut,
    path: &[String],
) -> Option<&'doc mut dyn TableLike> {
    let mut table: &mut dyn TableLike = doc.as_table_mut();
    for key in path {
        table = table.get_mut(key)?.as_table_like_mut()?;
    }
    Some(table)
}

/// Produce a requirement that admits `target`, preserving safe leading comparators.
///
/// Build metadata on `target` (`0.25.12+spec-1.1.0` → `0.25.12`) is stripped first: cargo ignores it
/// in a version requirement and warns on every invocation, so it must never reach the constraint. A
/// prerelease segment (`-rc1`) is kept — unlike build metadata, it is significant to a requirement.
///
/// A bare or caret requirement maps to the caret-equivalent on the target (`^1` → `^2.3.0`, `1` →
/// `2.3.0`); safe single comparators keep their operator (`>=1` → `>=2.3.0`, `~1.2` → `~2.3.0`).
/// A strict lower bound becomes inclusive (`>1` → `>=2.3.0`).
/// A comparator list keeps its upper bounds and a `1.2.*` its precision while they admit the target
/// (`>=1.4, <2` → `>=1.3.9, <2`, `1.4.*` → `1.3.*`).
/// Any other multi-comparator, wildcard, upper-bound-only, or not-equal requirement is replaced with
/// a caret on the target, the least surprising default that actually admits the target. Exact `=`
/// pins never reach here — they are held and skipped before apply.
fn bump_req(old: &str, target: &str) -> String {
    let target = target.split_once('+').map_or(target, |(base, _)| base);
    let trimmed = old.trim();
    if let Some(moved) = moved_bounds(trimmed, target)
        && crate::version::version_in_range(&moved, target)
    {
        return moved;
    }
    if trimmed.is_empty()
        || trimmed.contains(',')
        || trimmed.contains('*')
        || trimmed.contains('|')
        || trimmed.contains(char::is_whitespace)
    {
        return format!("^{target}");
    }
    if trimmed.starts_with('<') || trimmed.starts_with("!=") {
        return format!("^{target}");
    }
    if trimmed.starts_with('>') {
        return format!(">={target}");
    }
    for op in ["^", "~", "="] {
        if trimmed.starts_with(op) {
            return format!("{op}{target}");
        }
    }
    target.to_string()
}

/// `requirement` moved to `target` within its author's limits: a comparator list keeps every `<`
/// and `<=` as it is, and a `1.2.*` its precision.
fn moved_bounds(requirement: &str, target: &str) -> Option<String> {
    if requirement.contains(',') {
        let comparators: Vec<String> = requirement
            .split(',')
            .map(str::trim)
            .map(|comparator| {
                if comparator.starts_with('<') {
                    comparator.to_string()
                } else {
                    bump_req(comparator, target)
                }
            })
            .collect();
        return Some(comparators.join(", "));
    }
    let (major, minor) = requirement.strip_suffix(".*")?.split_once('.')?;
    let numeric = |part: &str| part.parse::<u64>().is_ok();
    if !numeric(major) || !numeric(minor) {
        return None;
    }
    let mut parts = target.split('.');
    Some(format!("{}.{}.*", parts.next()?, parts.next()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use indoc::indoc;

    fn member(name: &str, path: &str) -> MemberRef {
        MemberRef {
            name: name.to_string(),
            path: path.to_string(),
        }
    }

    #[test]
    fn bump_req_preserves_operator_family() {
        assert_eq!(bump_req("1", "2.3.0"), "2.3.0");
        assert_eq!(bump_req("^1.2", "2.3.0"), "^2.3.0");
        assert_eq!(bump_req("~1.2", "2.3.0"), "~2.3.0");
        assert_eq!(bump_req(">=1.0", "2.3.0"), ">=2.3.0");
        assert_eq!(bump_req(">1.0", "2.3.0"), ">=2.3.0");
        assert_eq!(bump_req(">=1, <2", "2.3.0"), "^2.3.0");
        assert_eq!(bump_req("<2", "2.3.0"), "^2.3.0");
        assert_eq!(bump_req("<=2", "2.3.0"), "^2.3.0");
    }

    /// `fix` lowers a requirement, which says nothing about the limit its author set above.
    #[test]
    fn bump_req_keeps_an_upper_bound_that_admits_the_target() {
        assert_eq!(bump_req(">=1.4.2, <1.6", "1.4.1"), ">=1.4.1, <1.6");
        assert_eq!(bump_req(">1.4, <=1.6", "1.5.0"), ">=1.5.0, <=1.6");
        assert_eq!(bump_req("1.4.2, <1.6", "1.4.1"), "1.4.1, <1.6");
        assert_eq!(bump_req("~1.4.2", "1.4.1"), "~1.4.1");
        assert_eq!(bump_req("2.6.*", "2.5.9"), "2.5.*");
        // One that excludes the target gives way.
        assert_eq!(bump_req(">=1.4.2, <1.6", "1.7.0"), "^1.7.0");
        assert_eq!(bump_req("2.*", "3.1.0"), "^3.1.0");
        assert_eq!(bump_req("2.6.*", "2.7.0-rc.1"), "^2.7.0-rc.1");
    }

    #[test]
    fn bump_req_strips_build_metadata_from_the_target() {
        // The toml ecosystem publishes versions like `0.25.12+spec-1.1.0`. Cargo ignores build
        // metadata in a requirement and warns, so it must not leak from the resolved version into the
        // rewritten constraint — across every comparator family. A prerelease segment is preserved.
        assert_eq!(bump_req("0.23", "0.25.12+spec-1.1.0"), "0.25.12");
        assert_eq!(bump_req("^0.23", "0.25.12+spec-1.1.0"), "^0.25.12");
        assert_eq!(bump_req("~0.23", "0.25.12+spec-1.1.0"), "~0.25.12");
        assert_eq!(bump_req(">=0.23", "0.25.12+spec-1.1.0"), ">=0.25.12");
        assert_eq!(bump_req(">0.23", "0.25.12+spec-1.1.0"), ">=0.25.12");
        assert_eq!(bump_req("<0.30", "0.25.12+spec-1.1.0"), "^0.25.12");
        // Prerelease is significant to a requirement and must survive the strip.
        assert_eq!(bump_req("1", "2.0.0-rc1+build.5"), "2.0.0-rc1");
    }

    #[test]
    fn rewrites_bare_string_requirement_in_member() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::create_dir_all(root.join("crates/app")).expect("mkdir");
        std::fs::write(
            root.join("crates/app/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "app"

                [dependencies]
                # pinned for a reason
                serde = "1"
            "#},
        )
        .expect("write");

        let rewrite = widen_constraint(
            root,
            &[member("app", "crates/app")],
            "serde",
            "1.0.0",
            "2.3.0",
            RewriteMode::Always,
        )
        .expect("widen");

        assert_eq!(
            rewrite.modified,
            vec![Utf8PathBuf::from("crates/app/Cargo.toml")]
        );
        let after = std::fs::read_to_string(root.join("crates/app/Cargo.toml")).expect("read");
        assert!(after.contains(r#"serde = "2.3.0""#), "{after}");
        assert!(
            after.contains("# pinned for a reason"),
            "comment kept: {after}"
        );
    }

    /// The issue #5 shape: `"2"` already admits `2.9.3`, so the default mode leaves both entry
    /// forms as written, while `--rewrite` normalizes them.
    #[test]
    fn auto_widen_keeps_a_requirement_that_already_admits_the_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::create_dir_all(root.join("shared")).expect("mkdir");
        let root_manifest = indoc::indoc! {r#"
            [workspace]
            members = ["shared"]

            [workspace.dependencies]
            pest = "2"
        "#};
        std::fs::write(root.join("Cargo.toml"), root_manifest).expect("write root");
        let member_manifest = indoc::indoc! {r#"
            [package]
            name = "shared"

            [dependencies]
            pest = "2"
            pest_derive = { version = "2", optional = true }
        "#};
        std::fs::write(root.join("shared/Cargo.toml"), member_manifest).expect("write member");
        let shared = [member("shared", "shared")];

        for name in ["pest", "pest_derive"] {
            let rewrite =
                widen_constraint(root, &shared, name, "2.0.0", "2.9.3", RewriteMode::Auto)
                    .expect("widen");
            assert!(
                rewrite.modified.is_empty(),
                "{name}: {:?}",
                rewrite.modified
            );
        }
        assert_eq!(
            std::fs::read_to_string(root.join("shared/Cargo.toml")).expect("read member"),
            member_manifest
        );
        assert_eq!(
            std::fs::read_to_string(root.join("Cargo.toml")).expect("read root"),
            root_manifest
        );

        for name in ["pest", "pest_derive"] {
            let rewrite =
                widen_constraint(root, &shared, name, "2.0.0", "2.9.3", RewriteMode::Always)
                    .expect("widen");
            assert_eq!(
                rewrite.modified,
                vec![Utf8PathBuf::from("shared/Cargo.toml")]
            );
        }
        let after = std::fs::read_to_string(root.join("shared/Cargo.toml")).expect("read member");
        assert!(after.contains(r#"pest = "2.9.3""#), "{after}");
        assert!(
            after.contains(r#"pest_derive = { version = "2.9.3", optional = true }"#),
            "{after}"
        );
    }

    /// A requirement that caps the target below it is widened in the default mode too.
    #[test]
    fn auto_widen_raises_a_requirement_that_caps_the_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::create_dir_all(root.join("crates/app")).expect("mkdir");
        std::fs::write(
            root.join("crates/app/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "app"

                [dependencies]
                serde = { version = "1", features = ["derive"] }
            "#},
        )
        .expect("write");

        let rewrite = widen_constraint(
            root,
            &[member("app", "crates/app")],
            "serde",
            "1.0.0",
            "2.3.0",
            RewriteMode::Auto,
        )
        .expect("widen");

        assert_eq!(
            rewrite.modified,
            vec![Utf8PathBuf::from("crates/app/Cargo.toml")]
        );
        let after = std::fs::read_to_string(root.join("crates/app/Cargo.toml")).expect("read");
        assert!(
            after.contains(r#"serde = { version = "2.3.0", features = ["derive"] }"#),
            "{after}"
        );
    }

    #[test]
    fn already_widened_member_leaves_the_workspace_entry_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::create_dir_all(root.join("crates/app")).expect("mkdir");
        let root_manifest = indoc::indoc! {r#"
            [workspace]
            members = ["crates/app"]

            [workspace.dependencies]
            serde = "1"
        "#};
        std::fs::write(root.join("Cargo.toml"), root_manifest).expect("write root");
        let member_manifest = indoc::indoc! {r#"
            [package]
            name = "app"

            [dependencies]
            serde = "2.3.0"
        "#};
        std::fs::write(root.join("crates/app/Cargo.toml"), member_manifest).expect("write member");

        let rewrite = widen_constraint(
            root,
            &[member("app", "crates/app")],
            "serde",
            "1.0.0",
            "2.3.0+build.1",
            RewriteMode::Always,
        )
        .expect("widen");

        assert_eq!(rewrite.modified, [] as [Utf8PathBuf; 0]);
        let root_after = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root");
        assert_eq!(root_after, root_manifest);
        let member_after =
            std::fs::read_to_string(root.join("crates/app/Cargo.toml")).expect("read member");
        assert_eq!(member_after, member_manifest);
    }

    #[test]
    fn rewrite_keeps_trailing_comments() {
        // A trailing comment is often the only record of why a requirement is what it is
        // (`html5ever = "0.39"  # must match markup5ever_rcdom`), so a bump must carry it along.
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::create_dir_all(root.join("crates/app")).expect("mkdir");
        std::fs::write(
            root.join("Cargo.toml"),
            indoc::indoc! {r#"
                [workspace]
                members = ["crates/app"]

                [workspace.dependencies]
                serde = "1"         # must match serde_derive
                toml = { version = "0.5", features = ["preserve_order"] } # pinned by the parser
            "#},
        )
        .expect("write root");
        std::fs::write(
            root.join("crates/app/Cargo.toml"),
            indoc::indoc! {r#"
                [package]
                name = "app"

                [dependencies]
                serde.workspace = true
                toml.workspace = true
            "#},
        )
        .expect("write member");

        widen_constraint(
            root,
            &[member("app", "crates/app")],
            "serde",
            "1.0.0",
            "2.3.0",
            RewriteMode::Always,
        )
        .expect("widen");
        widen_constraint(
            root,
            &[member("app", "crates/app")],
            "toml",
            "0.5.11",
            "1.1.2",
            RewriteMode::Always,
        )
        .expect("widen");

        let after = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root");
        assert!(
            after.contains("serde = \"2.3.0\"         # must match serde_derive\n"),
            "{after}"
        );
        assert!(
            after.contains(
                "toml = { version = \"1.1.2\", features = [\"preserve_order\"] } # pinned by the parser\n"
            ),
            "{after}"
        );
    }

    #[test]
    fn widens_the_section_that_binds_the_moving_version() {
        // A crate declared in `[dependencies]` and again in `[build-dependencies]` (rawloader's
        // `toml = "1"` beside `toml = "0.5"`) needs the second entry widened: stopping at the first
        // leaves it demanding the old major, and the stale lock line it owns can then never move —
        // while masking the failure behind the already-satisfied first entry.
        // That first entry binds another copy, with a move of its own.
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::create_dir_all(root.join("crates/app")).expect("mkdir");
        std::fs::write(
            root.join("crates/app/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "app"

                [dependencies]
                toml = "1"

                [build-dependencies]
                toml = "0.5"
            "#},
        )
        .expect("write");

        let rewrite = widen_constraint(
            root,
            &[member("app", "crates/app")],
            "toml",
            "0.5.11",
            "1.1.2",
            RewriteMode::Always,
        )
        .expect("widen");

        assert_eq!(
            rewrite.modified,
            vec![Utf8PathBuf::from("crates/app/Cargo.toml")]
        );
        let after = std::fs::read_to_string(root.join("crates/app/Cargo.toml")).expect("read");
        assert!(
            !after.contains(r#""0.5""#),
            "build-dependencies entry must be widened too: {after}"
        );
        assert!(after.contains(r#"toml = "1""#), "{after}");
        assert!(after.contains(r#"toml = "1.1.2""#), "{after}");
    }

    #[test]
    fn rewrites_table_version_and_keeps_features() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::write(
            root.join("Cargo.toml"),
            indoc! {r#"
                [dependencies]
                serde = { version = "^1.0", features = ["derive"] }
            "#},
        )
        .expect("write");

        let rewrite = widen_constraint(
            root,
            &[member("root", ".")],
            "serde",
            "1.0.0",
            "2.3.0",
            RewriteMode::Always,
        )
        .expect("widen");

        assert_eq!(rewrite.modified, vec![Utf8PathBuf::from("Cargo.toml")]);
        let after = std::fs::read_to_string(root.join("Cargo.toml")).expect("read");
        assert!(after.contains(r#"version = "^2.3.0""#), "{after}");
        assert!(
            after.contains(r#"features = ["derive"]"#),
            "features kept: {after}"
        );
        let repeated = widen_constraint(
            root,
            &[member("root", ".")],
            "serde",
            "1.0.0",
            "2.3.0",
            RewriteMode::Always,
        )
        .expect("widen again");
        assert_eq!(repeated.modified, [] as [Utf8PathBuf; 0]);
    }

    #[test]
    fn inherited_member_rewrites_workspace_dependencies_not_the_member() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::create_dir_all(root.join("crates/app")).expect("mkdir");
        std::fs::write(
            root.join("Cargo.toml"),
            indoc! {r#"
                [workspace]
                members = ["crates/app"]

                [workspace.dependencies]
                serde = "1"
            "#},
        )
        .expect("write root");
        let member_manifest = indoc! {r#"
            [package]
            name = "app"

            [dependencies]
            serde = { workspace = true, features = ["derive"] }
        "#};
        std::fs::write(root.join("crates/app/Cargo.toml"), member_manifest).expect("write member");

        let rewrite = widen_constraint(
            root,
            &[member("app", "crates/app")],
            "serde",
            "1.0.0",
            "2.3.0",
            RewriteMode::Always,
        )
        .expect("widen");

        assert_eq!(rewrite.modified, vec![Utf8PathBuf::from("Cargo.toml")]);
        let root_after = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root");
        assert!(root_after.contains(r#"serde = "2.3.0""#), "{root_after}");
        let member_after =
            std::fs::read_to_string(root.join("crates/app/Cargo.toml")).expect("read member");
        assert_eq!(
            member_after, member_manifest,
            "inherited member is untouched"
        );
    }

    #[test]
    fn rewrites_target_gated_dependency_in_member() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::create_dir_all(root.join("crates/mcp")).expect("mkdir");
        std::fs::write(
            root.join("crates/mcp/Cargo.toml"),
            indoc::indoc! {r#"
                [package]
                name = "mcp"

                [target.'cfg(unix)'.dependencies]
                nix = { version = "0.28", features = ["signal"] }
            "#},
        )
        .expect("write");

        let rewrite = widen_constraint(
            root,
            &[member("mcp", "crates/mcp")],
            "nix",
            "0.28.0",
            "0.31.3",
            RewriteMode::Always,
        )
        .expect("widen");

        assert_eq!(
            rewrite.modified,
            vec![Utf8PathBuf::from("crates/mcp/Cargo.toml")]
        );
        let after = std::fs::read_to_string(root.join("crates/mcp/Cargo.toml")).expect("read");
        assert!(after.contains(r#"version = "0.31.3""#), "{after}");
        assert!(
            after.contains(r#"features = ["signal"]"#),
            "features kept: {after}"
        );
    }

    #[test]
    fn transitive_only_dependency_is_not_editable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::write(
            root.join("Cargo.toml"),
            indoc! {r#"
            [dependencies]
            serde = "1"
        "#},
        )
        .expect("write");

        // `tokio` is declared nowhere — a transitive-only crate cannot be widened.
        let rewrite = widen_constraint(
            root,
            &[member("root", ".")],
            "tokio",
            "1.0.0",
            "2.3.0",
            RewriteMode::Always,
        )
        .expect("widen");
        assert_eq!(rewrite.modified, [] as [Utf8PathBuf; 0]);
    }

    /// A hakari-shaped generated manifest: two hash-aliased lines of one crate, a plain-key line,
    /// and an inherited line.
    const HACK_MANIFEST: &str = indoc::indoc! {r#"
        [package]
        name = "workspace-hack"

        ### BEGIN HAKARI SECTION
        [dependencies]
        hashbrown-3575ec1268b04181 = { package = "hashbrown", version = "0.15", features = ["serde"] }
        hashbrown-582f2526e08bb6a0 = { package = "hashbrown", version = "0.14", default-features = false, features = ["raw"] }
        itertools = { version = "0.13", features = ["use_std"] }
        serde = { workspace = true }

        [build-dependencies]
        itertools = { version = "0.13" }
        ### END HAKARI SECTION
    "#};

    fn hack_fixture() -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8").to_owned();
        std::fs::create_dir_all(root.join("crates/workspace-hack")).expect("mkdir");
        std::fs::write(root.join("crates/workspace-hack/Cargo.toml"), HACK_MANIFEST)
            .expect("write");
        (dir, root)
    }

    #[test]
    fn follow_rewrites_only_the_aliased_line_that_projects_the_moving_version() {
        let (_dir, root) = hack_fixture();
        let hack = member("workspace-hack", "crates/workspace-hack");

        let rewrite =
            follow_constraint(&root, &[hack], "hashbrown", "0.15.5", "0.17.1").expect("follow");

        assert_eq!(
            rewrite.modified,
            vec![Utf8PathBuf::from("crates/workspace-hack/Cargo.toml")]
        );
        let after =
            std::fs::read_to_string(root.join("crates/workspace-hack/Cargo.toml")).expect("read");
        assert!(
            after.contains(
                r#"hashbrown-3575ec1268b04181 = { package = "hashbrown", version = "0.17.1", features = ["serde"] }"#
            ),
            "the 0.15 projection follows, features kept: {after}"
        );
        assert!(
            after.contains(r#"version = "0.14", default-features = false, features = ["raw"]"#),
            "the 0.14 line projects a node that did not move: {after}"
        );
        assert!(
            after.contains("### BEGIN HAKARI SECTION"),
            "the generator's markers survive: {after}"
        );
    }

    /// The moving line's target is one a sibling entry already projects: bumped, both entries
    /// would resolve to the same node under different names, which cargo refuses, so the
    /// moving entry is dropped and the sibling carries the line — as a regeneration would.
    #[test]
    fn follow_removes_the_moving_entry_when_a_sibling_projects_the_target() {
        let (_dir, root) = hack_fixture();
        let hack = member("workspace-hack", "crates/workspace-hack");

        let rewrite =
            follow_constraint(&root, &[hack], "hashbrown", "0.14.5", "0.15.5").expect("follow");

        assert_eq!(
            rewrite.modified,
            vec![Utf8PathBuf::from("crates/workspace-hack/Cargo.toml")]
        );
        let after =
            std::fs::read_to_string(root.join("crates/workspace-hack/Cargo.toml")).expect("read");
        assert!(
            !after.contains("hashbrown-582f2526e08bb6a0"),
            "the 0.14 projection is gone: {after}"
        );
        assert!(
            after.contains(
                r#"hashbrown-3575ec1268b04181 = { package = "hashbrown", version = "0.15", features = ["serde"] }"#
            ),
            "the sibling projecting the target line is untouched: {after}"
        );
        assert!(after.contains(r#"itertools = { version = "0.13", features = ["use_std"] }"#));
    }

    /// A sibling that projects the target line in *another* section does not take over that
    /// section's contribution: the moving entry keeps its section and features, borrowing only
    /// the sibling's key so the two names cannot collide on one node.
    #[test]
    fn follow_renames_to_a_sibling_in_another_section_and_bumps_in_place() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::create_dir_all(root.join("hack")).expect("mkdir");
        std::fs::write(
            root.join("hack/Cargo.toml"),
            indoc::indoc! {r#"
                [dependencies]
                syn-old = { package = "syn", version = "1", features = ["full"] }

                [build-dependencies]
                syn-new = { package = "syn", version = "2", features = ["derive"] }
            "#},
        )
        .expect("write");

        follow_constraint(root, &[member("hack", "hack")], "syn", "1.0.109", "2.0.50")
            .expect("follow");

        let after = std::fs::read_to_string(root.join("hack/Cargo.toml")).expect("read");
        assert!(
            after.contains(
                r#"syn-new = { package = "syn", version = "2.0.50", features = ["full"] }"#
            ),
            "the normal-dependency line keeps its features under the shared name: {after}"
        );
        assert!(!after.contains("syn-old"), "{after}");
        assert!(
            after
                .contains(r#"syn-new = { package = "syn", version = "2", features = ["derive"] }"#),
            "the build-dependency line is untouched: {after}"
        );
    }

    /// A plain entry renamed to a sibling's key must still request its own crate: the rename
    /// adds `package = "<crate>"` (turning a bare requirement into a table), or cargo would
    /// request a registry crate spelled like the alias.
    #[test]
    fn follow_rename_keeps_the_package_identity_of_a_plain_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::create_dir_all(root.join("hack")).expect("mkdir");
        std::fs::write(
            root.join("hack/Cargo.toml"),
            indoc::indoc! {r#"
                [dependencies]
                syn = "1"
                serde = { version = "1", features = ["derive"] }

                [build-dependencies]
                syn-new = { package = "syn", version = "2" }
                serde-new = { package = "serde", version = "2" }
            "#},
        )
        .expect("write");
        let hack = member("hack", "hack");

        follow_constraint(
            root,
            std::slice::from_ref(&hack),
            "syn",
            "1.0.109",
            "2.0.50",
        )
        .expect("follow syn");
        follow_constraint(
            root,
            std::slice::from_ref(&hack),
            "serde",
            "1.0.200",
            "2.0.0",
        )
        .expect("follow serde");

        let after = std::fs::read_to_string(root.join("hack/Cargo.toml")).expect("read");
        assert!(
            after.contains(r#"syn-new = { version = "2.0.50", package = "syn" }"#),
            "a bare requirement becomes a table naming its crate: {after}"
        );
        assert!(
            after.contains(
                r#"serde-new = { version = "2.0.0", features = ["derive"], package = "serde" }"#
            ),
            "a table without `package` gains it: {after}"
        );
        assert!(
            !after.contains("\nsyn = ") && !after.contains("\nserde = "),
            "the plain keys are gone: {after}"
        );
    }

    /// A `git`, `path`, or `registry` entry of the same package name is another source: a
    /// crates.io move never touches it, and it never counts as a sibling.
    #[test]
    fn follow_ignores_entries_from_other_sources() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::create_dir_all(root.join("hack")).expect("mkdir");
        let manifest = indoc::indoc! {r#"
            [dependencies]
            foo-git = { package = "foo", git = "https://example.com/foo", rev = "abc", version = "1" }
            foo-private = { package = "foo", registry = "internal", version = "2" }
            foo = "1"
        "#};
        std::fs::write(root.join("hack/Cargo.toml"), manifest).expect("write");

        follow_constraint(root, &[member("hack", "hack")], "foo", "1.0.0", "2.0.0")
            .expect("follow");

        let after = std::fs::read_to_string(root.join("hack/Cargo.toml")).expect("read");
        assert!(
            after.contains(r#"foo = "2.0.0""#),
            "the crates.io line follows: {after}"
        );
        assert!(
            after.contains(r#"rev = "abc", version = "1""#)
                && after.contains(r#"registry = "internal", version = "2""#),
            "other sources are as written: {after}"
        );
    }

    #[test]
    fn follow_rewrites_every_section_and_keeps_inherited_entries() {
        let (_dir, root) = hack_fixture();
        let hack = member("workspace-hack", "crates/workspace-hack");

        follow_constraint(
            &root,
            std::slice::from_ref(&hack),
            "itertools",
            "0.13.0",
            "0.14.0",
        )
        .expect("follow");
        let after =
            std::fs::read_to_string(root.join("crates/workspace-hack/Cargo.toml")).expect("read");
        assert_eq!(
            after.matches(r#"version = "0.14.0""#).count(),
            2,
            "both the normal and the build-dependency line follow: {after}"
        );
        assert!(
            after.contains(r#"features = ["use_std"]"#),
            "features kept: {after}"
        );

        // An inherited entry is the workspace's requirement, not the generated manifest's.
        let rewrite =
            follow_constraint(&root, &[hack], "serde", "1.0.0", "2.0.0").expect("follow serde");
        assert_eq!(rewrite.modified, [] as [Utf8PathBuf; 0]);
        let unchanged =
            std::fs::read_to_string(root.join("crates/workspace-hack/Cargo.toml")).expect("read");
        assert!(
            unchanged.contains("serde = { workspace = true }"),
            "{unchanged}"
        );
    }

    #[test]
    fn follow_is_a_no_op_when_nothing_projects_the_moving_version() {
        let (_dir, root) = hack_fixture();
        let hack = member("workspace-hack", "crates/workspace-hack");

        // A move within a line the projection already admits changes nothing …
        let within = follow_constraint(
            &root,
            std::slice::from_ref(&hack),
            "hashbrown",
            "0.15.2",
            "0.15.5",
        )
        .expect("follow");
        assert_eq!(within.modified, [] as [Utf8PathBuf; 0]);
        // … nor does a crate the manifest never mentions, or a version no line admits.
        let absent = follow_constraint(
            &root,
            std::slice::from_ref(&hack),
            "tokio",
            "1.0.0",
            "2.0.0",
        )
        .expect("follow");
        assert_eq!(absent.modified, [] as [Utf8PathBuf; 0]);
        let other_line =
            follow_constraint(&root, &[hack], "hashbrown", "0.12.0", "0.17.1").expect("follow");
        assert_eq!(other_line.modified, [] as [Utf8PathBuf; 0]);
        let unchanged =
            std::fs::read_to_string(root.join("crates/workspace-hack/Cargo.toml")).expect("read");
        assert_eq!(unchanged, HACK_MANIFEST);
    }

    /// A crate is found by the package an entry declares, under any key and through the workspace
    /// table, and only the entry that binds the moving version is widened.
    #[test]
    fn widen_finds_a_renamed_entry_by_its_package() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or_else(|| eyre::eyre!("non-UTF-8 path"))?;
        std::fs::create_dir_all(root.join("app"))?;
        std::fs::write(
            root.join("Cargo.toml"),
            indoc! {r#"
                [workspace]
                members = ["app"]

                [workspace.dependencies]
                shared-bits = { package = "bitflags", version = "1.2" }
            "#},
        )?;
        std::fs::write(
            root.join("app/Cargo.toml"),
            indoc! {r#"
                [package]
                name = "app"

                [dependencies]
                bitflags = { package = "ryu", version = "1.0" }
                bits = { package = "bitflags", version = "1.3", features = ["std"] }
                bits2 = { package = "bitflags", version = "2.1" }
                forked = { package = "bitflags", version = "1.2", registry = "corp" }
                shared-bits.workspace = true
            "#},
        )?;

        let rewrite = widen_constraint(
            root,
            &[member("app", "app")],
            "bitflags",
            "1.3.2",
            "2.13.2",
            RewriteMode::Auto,
        )?;

        assert_eq!(rewrite.modified, ["Cargo.toml", "app/Cargo.toml"]);
        assert_eq!(
            std::fs::read_to_string(root.join("app/Cargo.toml"))?,
            indoc! {r#"
                [package]
                name = "app"

                [dependencies]
                bitflags = { package = "ryu", version = "1.0" }
                bits = { package = "bitflags", version = "2.13.2", features = ["std"] }
                bits2 = { package = "bitflags", version = "2.1" }
                forked = { package = "bitflags", version = "1.2", registry = "corp" }
                shared-bits.workspace = true
            "#}
        );
        assert!(
            std::fs::read_to_string(root.join("Cargo.toml"))?
                .contains(r#"shared-bits = { package = "bitflags", version = "2.13.2" }"#)
        );
        Ok(())
    }
}
