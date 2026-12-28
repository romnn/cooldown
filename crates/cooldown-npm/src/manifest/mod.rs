//! Reading and rewriting `package.json` dependency declarations.
//!
//! A dependency is "direct" exactly when the project declares it, regardless of which package
//! manager produced the lock, so the read side is the package-manager-agnostic source of truth for
//! the direct/transitive split. The write side widens the declaring manifest's version range before
//! the adapter asks the package manager to refresh the lockfile, which keeps workspace-member
//! mutations explicit instead of relying on root-scoped `add` commands.

pub(crate) mod workspaces;

use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{CoreError, MemberRef, ProjectMutationState, Result, RewriteMode};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};

/// The manifest fields whose keys name a directly-declared dependency.
const DEPENDENCY_FIELDS: [&str; 4] = [
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
];

/// The manifest fields a widen may rewrite: what the package *installs*.
///
/// `peerDependencies` is deliberately absent. That field is not a consumption declaration but a
/// contract the package publishes to its consumers, and [`bump_range`] *shifts* ranges rather than
/// only loosening them (`>=5.6.0 <5.6.2` → `^5.6.2`, `^18` → `^19`), which drops consumers the
/// author still supports — a breaking change to the package's own API, made as a side effect of
/// moving a lockfile pin. A local peer contract that excludes a target holds the move instead
/// (`partition_peer_held`), so the author edits that range deliberately; keeping the field
/// unwritten is also what lets the pre-apply peer snapshot stay valid for post-resolve
/// verification, since nothing in the run can move the contract underneath it.
const WIDENABLE_FIELDS: [&str; 3] = ["dependencies", "devDependencies", "optionalDependencies"];

/// Returns the set of package names the manifest declares as direct dependencies (across the
/// regular, dev, optional, and peer fields).
///
/// # Errors
///
/// Returns a [`CoreError`] if the manifest cannot be read or is not valid JSON.
pub fn direct_names(manifest: &Utf8Path) -> Result<HashSet<String>> {
    let content = std::fs::read_to_string(manifest)?;
    let doc: serde_json::Value =
        serde_json::from_str(&content).map_err(|e| CoreError::Parse(format!("{manifest}: {e}")))?;
    let mut names = HashSet::new();
    for field in DEPENDENCY_FIELDS {
        if let Some(obj) = doc.get(field).and_then(|v| v.as_object()) {
            names.extend(obj.keys().cloned());
        }
    }
    Ok(names)
}

/// Every declared version range/specifier for `name` in this manifest: each install field's, in
/// field order, or the `peerDependencies` range alone when no install field declares it.
///
/// Empty when the manifest is absent or does not declare `name`.
/// A name declared in several install fields yields each of them, since every one of them must
/// admit a target the lock moves to, and [`widen_constraints`] rewrites them all.
/// Protocol specifiers (`catalog:`, `workspace:`) are kept verbatim; they admit no semver target.
///
/// # Errors
///
/// Returns a [`CoreError`] if the manifest exists but cannot be read or is not valid JSON.
pub fn declared_ranges(manifest: &Utf8Path, name: &str) -> Result<Vec<String>> {
    let Some(doc) = read_manifest(manifest)? else {
        return Ok(Vec::new());
    };
    let range_in = |field: &str| {
        doc.get(field)
            .and_then(|section| section.get(name))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let install: Vec<String> = WIDENABLE_FIELDS
        .iter()
        .filter_map(|field| range_in(field))
        .collect();
    if install.is_empty() {
        return Ok(range_in("peerDependencies").into_iter().collect());
    }
    Ok(install)
}

/// The parsed manifest, or `None` when it does not exist.
pub(crate) fn read_manifest(manifest: &Utf8Path) -> Result<Option<Value>> {
    let content = match std::fs::read_to_string(manifest) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(CoreError::Filesystem(format!("{manifest}: {err}"))),
    };
    serde_json::from_str(&content)
        .map(Some)
        .map_err(|err| CoreError::Parse(format!("{manifest}: {err}")))
}

/// An exact install-field pin, in one of a change's declaring manifests, that excludes its target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcludingPin {
    /// The declaring manifest, project-relative and `/`-separated.
    pub manifest: String,
    /// The install field holding the pin.
    pub field: &'static str,
    /// The pinned version, verbatim.
    pub range: String,
}

/// A declaring manifest that exists but could not be read or parsed.
#[derive(Debug)]
pub struct UnreadableManifest {
    /// The manifest, project-relative and `/`-separated.
    pub manifest: String,
    /// Why it could not be read.
    pub error: CoreError,
}

/// The first exact install-field pin of `name` in the manifests `members` own under `root` that
/// excludes `target`, in [`manifest_rels`] and field order.
///
/// The lock need not show such a pin: pnpm records one specifier per importer, so a pin in a second
/// install field beside a caret is visible only here.
/// Yet [`widen_constraints`] rewrites every install field, so moving the lock past the pin means
/// either rewriting it or leaving the lock outside it.
/// A missing manifest declares nothing.
///
/// # Errors
///
/// Returns the [`UnreadableManifest`] when a declaring manifest exists but cannot be read or parsed,
/// since an unread pin cannot be ruled out.
pub fn excluding_exact_pin(
    root: &Utf8Path,
    members: &[MemberRef],
    name: &str,
    target: &str,
) -> std::result::Result<Option<ExcludingPin>, UnreadableManifest> {
    for rel in manifest_rels(members) {
        let manifest = display_rel(&rel);
        let doc = read_manifest(&root.join(&rel)).map_err(|error| UnreadableManifest {
            manifest: manifest.clone(),
            error,
        })?;
        let Some(doc) = doc else {
            continue;
        };
        for field in WIDENABLE_FIELDS {
            let Some(range) = doc
                .get(field)
                .and_then(|section| section.get(name))
                .and_then(Value::as_str)
            else {
                continue;
            };
            if crate::version::is_exact_npm_specifier(range)
                && !crate::version::version_in_range(range, target)
            {
                return Ok(Some(ExcludingPin {
                    manifest,
                    field,
                    range: range.to_string(),
                }));
            }
        }
    }
    Ok(None)
}

/// One install-field declaration of a dependency, located by its owning member and field.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DeclarationKey {
    /// The owning member's directory, project-relative and `/`-separated (`.` for the root).
    pub member: String,
    /// The install field declaring it.
    pub field: &'static str,
    /// The declared dependency name.
    pub dependency: String,
}

impl DeclarationKey {
    /// The owning manifest, project-relative and `/`-separated, as a message names it.
    #[must_use]
    pub fn manifest(&self) -> String {
        manifest_of_member(&self.member)
    }
}

/// The manifest of the member at the `/`-separated `member` path (`.` for the root), as a message
/// names it.
#[must_use]
pub fn manifest_of_member(member: &str) -> String {
    if member == "." {
        "package.json".to_string()
    } else {
        format!("{member}/package.json")
    }
}

/// An exact install-field pin a manifest declares, verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExactDeclaration {
    /// Where the pin is declared.
    pub key: DeclarationKey,
    /// The pinned version as written (`1.2.3`, `=1.2.3`), or as the manager reads it from a
    /// protocol reference (Yarn Berry's `npm:1.2.3` pins `1.2.3`).
    pub pin: String,
}

/// Every exact pin in the install fields of the manifest `content` owned by `member`, in field
/// order.
///
/// Read from the manifest rather than the lock: pnpm records one specifier per importer, so a pin
/// in a second install field beside a caret is visible only here.
/// Peer contracts are not install pins and stay with the peer checks.
///
/// `pin_of` reads each declaration as its manager does ([`NodeLock::install_pin`]): given the
/// dependency's name and its specifier, it returns the exact version the declaration pins, or
/// `None` for one that pins none.
///
/// [`NodeLock::install_pin`]: crate::lock::NodeLock::install_pin
///
/// # Errors
///
/// Returns [`CoreError::Parse`] when `content` is not a JSON manifest.
pub(crate) fn exact_install_declarations(
    member: &str,
    content: &str,
    pin_of: impl for<'a> Fn(&str, &'a str) -> Option<&'a str>,
) -> Result<Vec<ExactDeclaration>> {
    let doc: Value = serde_json::from_str(content)
        .map_err(|err| CoreError::Parse(format!("{}: {err}", manifest_of_member(member))))?;
    let mut declarations = Vec::new();
    for field in WIDENABLE_FIELDS {
        let Some(section) = doc.get(field).and_then(Value::as_object) else {
            continue;
        };
        for (dependency, specifier) in section {
            let Some(specifier) = specifier.as_str() else {
                continue;
            };
            if let Some(pin) = pin_of(dependency, specifier) {
                declarations.push(ExactDeclaration {
                    key: DeclarationKey {
                        member: member.to_string(),
                        field,
                        dependency: dependency.clone(),
                    },
                    pin: pin.to_string(),
                });
            }
        }
    }
    Ok(declarations)
}

/// The owning member of the project-relative manifest `rel`: its directory, `/`-separated, or `.`
/// for the root manifest.
#[must_use]
pub fn member_of_manifest(rel: &Utf8Path) -> String {
    match rel.parent() {
        Some(parent) if !parent.as_str().is_empty() => display_rel(parent),
        _ => ".".to_string(),
    }
}

/// A project-relative path as it leaves the process in a message: `/`-separated on every platform.
pub fn display_rel(rel: &Utf8Path) -> String {
    rel.components()
        .map(|component| component.as_str())
        .collect::<Vec<_>>()
        .join("/")
}

/// Every install-field range declaring `name` in this manifest, in field order.
///
/// A name declared in several install fields yields each of them, since [`widen_constraints`]
/// rewrites them all.
/// Unlike [`declared_ranges`], a missing manifest is an error and a peer contract never counts.
/// Protocol specifiers (`catalog:`, `workspace:`, `npm:` aliases) are skipped, as the widen never
/// rewrites them.
///
/// # Errors
///
/// Returns a [`CoreError`] if the manifest is absent, cannot be read, or is not valid JSON: a
/// caller confirming that no declaration forbids a widen cannot treat a missing manifest as one
/// that declares nothing.
pub fn install_ranges(manifest: &Utf8Path, name: &str) -> Result<Vec<String>> {
    let content = std::fs::read_to_string(manifest)
        .map_err(|e| CoreError::Filesystem(format!("{manifest}: {e}")))?;
    let doc: serde_json::Value =
        serde_json::from_str(&content).map_err(|e| CoreError::Parse(format!("{manifest}: {e}")))?;
    Ok(WIDENABLE_FIELDS
        .iter()
        .filter_map(|field| {
            doc.get(field)
                .and_then(|section| section.get(name))
                .and_then(serde_json::Value::as_str)
        })
        .filter(|range| !range.contains(':'))
        .map(str::to_string)
        .collect())
}

/// Which declarations name a dependency and where npm must run a member-owned exact pin.
///
/// The apply distinguishes "nobody declares this" (skip it) from "declared, but only in a field
/// cooldown may not write" (move the lock while restoring every manifest to its authorized bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declarations {
    /// Where candidate manifests declare it in install fields.
    pub install: Option<InstallScope>,
    /// Where candidate manifests declare it in a published-contract field.
    pub peer: Option<InstallScope>,
}

/// The npm command scope that reaches declarations the root does not hold itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallScope {
    /// The root manifest declares it, so npm's default scope reaches it.
    Root,
    /// Only workspace members declare the dependency.
    Workspaces(Vec<String>),
}

impl InstallScope {
    /// Widens `scope` to reach the manifest at project-relative `rel`: the root's takes the
    /// default scope, which a member's never narrows.
    fn record(scope: &mut Option<Self>, rel: &Utf8Path) {
        if rel == Utf8Path::new("package.json") {
            *scope = Some(InstallScope::Root);
            return;
        }
        let Some(parent) = rel.parent().filter(|path| !path.as_str().is_empty()) else {
            return;
        };
        match scope {
            Some(InstallScope::Workspaces(paths)) => paths.push(parent.as_str().to_string()),
            Some(InstallScope::Root) => {}
            None => *scope = Some(InstallScope::Workspaces(vec![parent.as_str().to_string()])),
        }
    }
}

impl Declarations {
    /// No manifest declares the dependency at all: the caller has nothing to widen and nothing to
    /// preserve, so the change is not eligible (rewriting would add a spurious root dependency).
    #[must_use]
    pub const fn absent(&self) -> bool {
        self.install.is_none() && self.peer.is_none()
    }

    /// Whether at least one candidate manifest has an install declaration.
    #[must_use]
    pub const fn has_install(&self) -> bool {
        self.install.is_some()
    }

    /// Workspace paths that scope npm's exact pin to the manifests declaring the dependency, so
    /// the pin saves into those and no other: the installing members, else the members declaring
    /// it only as a peer.
    /// Empty when the root declares it, for which npm's default scope saves into the root's.
    #[must_use]
    pub fn pin_workspaces(&self) -> &[String] {
        match self.install.as_ref().or(self.peer.as_ref()) {
            Some(InstallScope::Workspaces(paths)) => paths,
            Some(InstallScope::Root) | None => &[],
        }
    }
}

/// Classifies how the manifests that could own `change` declare `name` (see [`Declarations`]).
///
/// # Errors
///
/// Returns a [`CoreError`] if a candidate manifest exists but cannot be read or parsed.
pub fn declarations(root: &Utf8Path, members: &[MemberRef], name: &str) -> Result<Declarations> {
    let mut out = Declarations {
        install: None,
        peer: None,
    };
    for rel in manifest_rels(members) {
        let abs = root.join(&rel);
        let content = match std::fs::read_to_string(&abs) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let doc: Value =
            serde_json::from_str(&content).map_err(|e| CoreError::Parse(format!("{abs}: {e}")))?;
        let declares = |field: &str| {
            doc.get(field)
                .and_then(|section| section.get(name))
                .and_then(Value::as_str)
                .is_some()
        };
        if WIDENABLE_FIELDS.iter().copied().any(declares) {
            InstallScope::record(&mut out.install, &rel);
        }
        if declares("peerDependencies") {
            InstallScope::record(&mut out.peer, &rel);
        }
    }
    Ok(out)
}

/// The `package.json` of the workspace member at `path` (`.` or empty for the root).
#[must_use]
pub fn member_manifest(root: &Utf8Path, path: &str) -> Utf8PathBuf {
    if path.is_empty() || path == "." {
        root.join("package.json")
    } else {
        root.join(path).join("package.json")
    }
}

/// How one member manifest declares a package: the fields naming it with their ranges, and whether
/// the package is private.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberDeclaration {
    /// Each manifest field naming the package with its range, in [`DEPENDENCY_FIELDS`] order.
    pub entries: Vec<FieldRange>,
    /// The manifest's `private: true` — an application nobody consumes, whose `peerDependencies`
    /// publish a contract to no one.
    pub private: bool,
}

/// One manifest field's declaration of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldRange {
    /// The manifest field (`dependencies`, `peerDependencies`, …).
    pub field: &'static str,
    /// The declared range or specifier, verbatim.
    pub range: String,
}

/// One distinct range a member declares a package at, with every field that spells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeFields {
    /// The declared range or specifier, verbatim.
    pub range: String,
    /// The fields declaring exactly this range, in [`DEPENDENCY_FIELDS`] order.
    pub fields: Vec<&'static str>,
}

impl MemberDeclaration {
    /// The distinct declared ranges, in the order their first field appears, each with the fields
    /// spelling it.
    #[must_use]
    pub fn by_range(&self) -> Vec<RangeFields> {
        let mut grouped: Vec<RangeFields> = Vec::new();
        for entry in &self.entries {
            match grouped.iter_mut().find(|group| group.range == entry.range) {
                Some(group) => group.fields.push(entry.field),
                None => grouped.push(RangeFields {
                    range: entry.range.clone(),
                    fields: vec![entry.field],
                }),
            }
        }
        grouped
    }

    /// Whether the package is declared only as a published peer contract.
    /// pnpm auto-installs such a peer and records it in the importer's lock entry, but
    /// `pnpm update` has no install field to advance, so the importer's copy never moves.
    #[must_use]
    pub fn is_peer_only(&self) -> bool {
        matches!(self.entries.as_slice(), [only] if only.field == "peerDependencies")
    }
}

/// Reads how the member at `path` declares `name`: `None` when the manifest is absent or does not
/// declare it in any field.
///
/// # Errors
///
/// Returns a [`CoreError`] if the manifest exists but cannot be read or is not valid JSON.
pub fn member_declaration(
    root: &Utf8Path,
    path: &str,
    name: &str,
) -> Result<Option<MemberDeclaration>> {
    let Some(doc) = read_manifest(&member_manifest(root, path))? else {
        return Ok(None);
    };
    let entries: Vec<FieldRange> = DEPENDENCY_FIELDS
        .iter()
        .copied()
        .filter_map(|field| {
            let range = doc
                .get(field)
                .and_then(|section| section.get(name))
                .and_then(Value::as_str)?;
            Some(FieldRange {
                field,
                range: range.to_string(),
            })
        })
        .collect();
    if entries.is_empty() {
        return Ok(None);
    }
    Ok(Some(MemberDeclaration {
        entries,
        private: doc.get("private").and_then(Value::as_bool).unwrap_or(false),
    }))
}

/// Finds the most restrictive explicit upper bound among the manifests declaring this resolved
/// dependency line.
///
/// Every declaration counts ([`declared_ranges`]), so a bound in `devDependencies` caps a target
/// that the caret beside it in `dependencies` would admit.
///
/// # Errors
///
/// Returns a [`CoreError`] if a candidate manifest cannot be read or parsed.
pub fn declared_bound(
    root: &Utf8Path,
    members: &[MemberRef],
    name: &str,
) -> Result<Option<String>> {
    let manifests: BTreeSet<Utf8PathBuf> = if members.is_empty() {
        BTreeSet::from([member_manifest(root, ".")])
    } else {
        members
            .iter()
            .map(|member| member_manifest(root, &member.path))
            .collect()
    };
    let mut ranges = Vec::new();
    for manifest in manifests {
        ranges.extend(declared_ranges(&manifest, name)?);
    }
    Ok(crate::version::most_restrictive_declared_bound(ranges))
}

/// The manifests that may declare a dependency change, as project-root-relative paths.
///
/// With member attribution these are exactly the declaring members' manifests, in attribution
/// order and deduplicated, the root's among them only when the root importer (`.`) is one of them:
/// a run that excludes or does not select the root must never rewrite its manifest, so the root is
/// not a fallback owner.
/// Without attribution (a legacy lock, a single-package project) the root manifest is the only
/// candidate.
#[must_use]
pub fn manifest_rels(members: &[MemberRef]) -> Vec<Utf8PathBuf> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    if members.is_empty() {
        push_manifest_rel(&mut out, &mut seen, Utf8PathBuf::from("package.json"));
    }
    for member in members {
        let rel = if member.path.is_empty() || member.path == "." {
            Utf8PathBuf::from("package.json")
        } else {
            Utf8Path::new(&member.path).join("package.json")
        };
        push_manifest_rel(&mut out, &mut seen, rel);
    }
    out
}

fn push_manifest_rel(
    out: &mut Vec<Utf8PathBuf>,
    seen: &mut BTreeSet<Utf8PathBuf>,
    rel: Utf8PathBuf,
) {
    if seen.insert(rel.clone()) {
        out.push(rel);
    }
}

/// The package manifests rewritten for one change.
#[derive(Debug, Default)]
pub struct ManifestRewrite {
    /// Project-root-relative paths of the manifests that were modified.
    pub modified: Vec<Utf8PathBuf>,
    /// Every declaration rewritten, with the specifier cooldown wrote for it.
    pub rewritten: Vec<RewrittenDeclaration>,
}

/// One install-field declaration a widen rewrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewrittenDeclaration {
    /// Where the declaration lives.
    pub key: DeclarationKey,
    /// The specifier cooldown wrote in place of the old one.
    pub replacement: String,
}

/// Rewrites `name` in each declaring `package.json` according to `mode`.
///
/// [`RewriteMode::Auto`] preserves declarations that already admit `target` and widens only the
/// incompatible install declarations. [`RewriteMode::Always`] rewrites every install declaration.
///
/// Each manifest is rendered from the bytes `state` expects there and written through
/// [`ProjectMutationState::write_owned`], so the widen is cooldown's own write, and a manifest
/// someone else changed meanwhile is refused rather than rewritten.
///
/// An empty write set means no install declaration was authorized to change: the target may already
/// be compatible, the dependency may be peer-only, or it may be undeclared. Callers use
/// [`declarations`] to distinguish those eligibility states.
///
/// # Errors
///
/// Returns [`CoreError::LockConflict`] when a manifest is not in `state` or no longer holds what
/// it expects, and [`CoreError::Parse`] when a manifest is not a JSON document.
pub fn widen_constraints(
    state: &mut ProjectMutationState,
    members: &[MemberRef],
    name: &str,
    target: &str,
    mode: RewriteMode,
) -> Result<ManifestRewrite> {
    let mut rewrite = ManifestRewrite::default();
    for rel in manifest_rels(members) {
        let Some(expected) = state.file(&rel) else {
            return Err(CoreError::LockConflict(format!(
                "{rel} is not in the mutation write set; left it untouched"
            )));
        };
        let Some(content) = expected.contents() else {
            continue;
        };
        let content = std::str::from_utf8(content)
            .map_err(|error| CoreError::Parse(format!("{rel}: {error}")))?;
        let Some(WidenedManifest { text, fields }) =
            widen_manifest(content, &rel, name, target, mode)?
        else {
            continue;
        };
        state.write_owned(&rel, text.as_bytes())?;
        let member = member_of_manifest(&rel);
        rewrite.rewritten.extend(
            fields
                .into_iter()
                .map(|FieldRewrite { field, replacement }| RewrittenDeclaration {
                    key: DeclarationKey {
                        member: member.clone(),
                        field,
                        dependency: name.to_string(),
                    },
                    replacement,
                }),
        );
        rewrite.modified.push(rel);
    }
    Ok(rewrite)
}

/// One field of one manifest a widen rewrote.
struct FieldRewrite {
    field: &'static str,
    replacement: String,
}

/// One manifest's widened text and the fields the widen rewrote in it.
struct WidenedManifest {
    text: String,
    fields: Vec<FieldRewrite>,
}

/// The manifest `content`, the text of `manifest`, with `name` widened as `mode` says, or `None`
/// when no field changes.
fn widen_manifest(
    content: &str,
    manifest: &Utf8Path,
    name: &str,
    target: &str,
    mode: RewriteMode,
) -> Result<Option<WidenedManifest>> {
    let doc: Value =
        serde_json::from_str(content).map_err(|e| CoreError::Parse(format!("{manifest}: {e}")))?;
    let mut rewritten = content.to_string();
    let mut changed = Vec::new();
    for field in WIDENABLE_FIELDS {
        let Some(range) = doc
            .get(field)
            .and_then(|section| section.get(name))
            .and_then(Value::as_str)
        else {
            continue;
        };
        // A protocol-form specifier (`catalog:`, `workspace:^`, `npm:pkg@^1`, `file:…`, `git+…`)
        // is not a semver range: rewriting it to `^target` would sever the indirection it encodes
        // (a pnpm catalog pin, a workspace link, an alias) instead of widening a constraint —
        // permanently, since a widen is a committed edit. This holds in every mode: even
        // `Always` may only reshape ranges, never replace a protocol reference. The resolve and
        // its verification still report whether the target landed.
        if range.contains(':') {
            continue;
        }
        if mode == RewriteMode::Auto && crate::version::version_in_range(range, target) {
            continue;
        }
        let next = bump_range(range, target);
        if next == range {
            continue;
        }
        rewritten =
            replace_declared_range(&rewritten, field, name, range, &next).ok_or_else(|| {
                CoreError::Parse(format!("{manifest}: could not locate {field}.{name}"))
            })?;
        changed.push(FieldRewrite {
            field,
            replacement: next,
        });
    }
    Ok((!changed.is_empty()).then_some(WidenedManifest {
        text: rewritten,
        fields: changed,
    }))
}

/// The manifest `content`, the text of `manifest`, with every declaration of `name` pinned to
/// exactly `version`, or `None` when it declares none it can pin.
///
/// Unlike a widen, this is a temporary edit that the landing restores byte for byte before it is
/// judged, so it pins peer declarations too, whatever range each holds, and serializes the
/// document afresh rather than editing its text.
/// A protocol-form specifier (`catalog:`, `workspace:`, `npm:` alias, `file:`) is no range of the
/// name's registry releases, so it is left as it is.
///
/// # Errors
///
/// Returns [`CoreError::Parse`] when `content` is not a JSON document.
pub(crate) fn pin_declarations(
    content: &str,
    manifest: &Utf8Path,
    name: &str,
    version: &str,
) -> Result<Option<String>> {
    let parse = |e: serde_json::Error| CoreError::Parse(format!("{manifest}: {e}"));
    let mut doc: Value = serde_json::from_str(content).map_err(parse)?;
    let mut pinned = false;
    for field in DEPENDENCY_FIELDS {
        if let Some(declared) = doc
            .get_mut(field)
            .and_then(|section| section.get_mut(name))
            .filter(|declared| {
                declared
                    .as_str()
                    .is_some_and(|range| !range.contains(':') && range != version)
            })
        {
            *declared = Value::String(version.to_string());
            pinned = true;
        }
    }
    if !pinned {
        return Ok(None);
    }
    serde_json::to_string_pretty(&doc).map(Some).map_err(parse)
}

/// Produce an npm range admitting `target`, preserving safe leading operators.
///
/// Build metadata on `target` (`1.2.3+build` → `1.2.3`) is stripped first: npm's semver ignores it in
/// range matching, so carrying it into the declared range would be meaningless noise. A prerelease
/// segment (`-rc1`) is kept — unlike build metadata, it is significant to a range.
///
/// An exact pin in any spelling node-semver reads ([`crate::version::exact_pin_version`]) stays
/// exact, with its spelling normalized: a bare `1.2.3` or `v1.2.3` becomes the bare target, and an
/// `=` equality (`=v1.2.3`, `= v1.2.3`) becomes `=target`.
/// A pin already admitting `target` is returned verbatim, so a rewrite that only shifts ranges
/// never respells a pin it did not need to move.
pub(crate) fn bump_range(old: &str, target: &str) -> String {
    let target = target.split_once('+').map_or(target, |(base, _)| base);
    let trimmed = old.trim();
    // This runs before the whitespace fallback, which would turn a spaced `= v1.2.3` into a caret.
    if crate::version::exact_pin_version(trimmed).is_some() {
        if crate::version::version_in_range(trimmed, target) {
            return old.to_string();
        }
        return if trimmed.starts_with('=') {
            format!("={target}")
        } else {
            target.to_string()
        };
    }
    // A wildcard is judged by version component, so a prerelease tag that merely contains an
    // `x` (`~20.0.0-next.1`) keeps its operator.
    let wildcard =
        crate::version::is_x_range(trimmed.trim_start_matches(['^', '~', '=', '>', '<']));
    if trimmed.is_empty()
        || trimmed.contains("||")
        || trimmed.contains(" - ")
        || trimmed.contains(',')
        || wildcard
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
    format!("^{target}")
}

/// Replace the string value of `name` within the top-level `field` object, returning the rewritten
/// document or `None` when the `field`→`name`→`old` path is not present verbatim.
///
/// The edit is byte-targeted: it locates the value by walking to the named top-level object, then to
/// the key *inside* that object, and rewrites only the value span. So a key that happens to equal the
/// value (a bare-specifier import), or an identical string living in another top-level object (a Deno
/// `scopes` entry), is never mistaken for the value — and the rest of the file stays byte-identical.
pub(crate) fn replace_declared_range(
    content: &str,
    field: &str,
    name: &str,
    old: &str,
    new: &str,
) -> Option<String> {
    let field_key = serde_json::to_string(field).ok()?;
    let name_key = serde_json::to_string(name).ok()?;
    let old_value = serde_json::to_string(old).ok()?;
    let new_value = serde_json::to_string(new).ok()?;
    let object_start = find_top_level_object_for_key(content, &field_key)?;
    let object_end = find_matching_brace(content, object_start)?;
    let section = content.get(object_start + 1..object_end)?;
    let span = find_string_value_for_key(section, &name_key, &old_value)?;
    let value_start = object_start + 1 + span.start;
    let value_end = object_start + 1 + span.end;
    let mut out = content.to_string();
    out.replace_range(value_start..value_end, &new_value);
    Some(out)
}

/// `content` without the entries of its top-level object `field`, or of an array in it, that are
/// written as `entry`, or `None` when it has no such object.
///
/// Everything else keeps its bytes, the line breaks and indentation around the entries included.
pub(crate) fn remove_entries(content: &str, field: &str, entry: &str) -> Option<String> {
    let start = find_top_level_object_for_key(content, &serde_json::to_string(field).ok()?)?;
    let end = find_matching_brace(content, start)?;
    let mut object = content.get(start..end)?.to_string();
    while let Some((before, after)) = object.split_once(entry) {
        object = match after.strip_prefix(',') {
            Some(after) => format!("{before}{}", after.trim_start()),
            // The last entry takes the comma of the one before it along
            None => format!("{}{after}", before.trim_end().trim_end_matches(',')),
        };
    }
    Some([content.get(..start)?, &object, content.get(end..)?].concat())
}

fn find_top_level_object_for_key(content: &str, key: &str) -> Option<usize> {
    let bytes = content.as_bytes();
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes.get(index).copied()?;
        match byte {
            b'"' => {
                let end = scan_string_end(bytes, index)?;
                if depth == 1 && content.get(index..end) == Some(key) {
                    let colon = skip_ws(bytes, end);
                    if bytes.get(colon) == Some(&b':') {
                        let value = skip_ws(bytes, colon + 1);
                        if bytes.get(value) == Some(&b'{') {
                            return Some(value);
                        }
                    }
                }
                index = end;
            }
            b'{' => {
                depth += 1;
                index += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                index += 1;
            }
            _ => index += 1,
        }
    }
    None
}

/// The byte span of a quoted JSON string value within the searched section, quotes included.
struct StringValueSpan {
    /// Byte offset of the value's opening quote.
    start: usize,
    /// Byte offset one past the value's closing quote.
    end: usize,
}

fn find_string_value_for_key(section: &str, key: &str, value: &str) -> Option<StringValueSpan> {
    let bytes = section.as_bytes();
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes.get(index).copied()?;
        match byte {
            b'"' => {
                let end = scan_string_end(bytes, index)?;
                if depth == 0 && section.get(index..end) == Some(key) {
                    let colon = skip_ws(bytes, end);
                    if bytes.get(colon) == Some(&b':') {
                        let value_start = skip_ws(bytes, colon + 1);
                        let value_end = scan_string_end(bytes, value_start)?;
                        if section.get(value_start..value_end) == Some(value) {
                            return Some(StringValueSpan {
                                start: value_start,
                                end: value_end,
                            });
                        }
                    }
                }
                index = end;
            }
            b'{' | b'[' => {
                depth += 1;
                index += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                index += 1;
            }
            _ => index += 1,
        }
    }
    None
}

fn find_matching_brace(content: &str, open: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    if bytes.get(open) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut index = open;
    while index < bytes.len() {
        let byte = bytes.get(index).copied()?;
        match byte {
            b'"' => index = scan_string_end(bytes, index)?,
            b'{' => {
                depth += 1;
                index += 1;
            }
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
                index += 1;
            }
            _ => index += 1,
        }
    }
    None
}

fn scan_string_end(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut escaped = false;
    let mut index = start + 1;
    while index < bytes.len() {
        let byte = bytes.get(index).copied()?;
        match byte {
            b'\\' if !escaped => escaped = true,
            b'"' if !escaped => return Some(index + 1),
            _ => escaped = false,
        }
        index += 1;
    }
    None
}

fn skip_ws(bytes: &[u8], mut index: usize) -> usize {
    while bytes
        .get(index)
        .is_some_and(|b| matches!(b, b' ' | b'\n' | b'\r' | b'\t'))
    {
        index += 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;
    use indoc::indoc;

    /// Every declaration of the name is pinned, a JSON-escaped range among them, while a protocol
    /// specifier and other names stay as they are.
    #[test]
    fn pin_declarations_pins_every_range_of_the_name() -> Result<()> {
        let manifest = indoc! {r#"
            {
                "dependencies": { "semver": "^7.6.0", "ms": "^2.1.0" },
                "devDependencies": { "semver": "npm:semver@7.6.0" },
                "peerDependencies": { "semver": "\u003e=7.0.0" }
            }"#};

        let pinned = pin_declarations(manifest, Utf8Path::new("package.json"), "semver", "7.8.5")?
            .ok_or_else(|| CoreError::System("nothing was pinned".into()))?;

        let pinned: Value =
            serde_json::from_str(&pinned).map_err(|e| CoreError::Parse(e.to_string()))?;
        assert_eq!(
            pinned,
            serde_json::json!({
                "dependencies": { "semver": "7.8.5", "ms": "^2.1.0" },
                "devDependencies": { "semver": "npm:semver@7.6.0" },
                "peerDependencies": { "semver": "7.8.5" }
            })
        );
        Ok(())
    }

    /// Widens `name` in the manifests under `root` as an apply does, from a write set holding
    /// them.
    fn widen_in(
        root: &Utf8Path,
        members: &[MemberRef],
        name: &str,
        target: &str,
        mode: RewriteMode,
    ) -> Result<ManifestRewrite> {
        let journal = cooldown_core::ProjectMutationJournal::capture(root, manifest_rels(members))?;
        let mut state = journal.state_for(&journal)?;
        widen_constraints(&mut state, members, name, target, mode)
    }

    /// A `package.json` written into a temporary directory.
    struct ManifestFixture {
        /// Owns the temporary directory; dropping it deletes the manifest, so it must stay bound
        /// for as long as the path is read.
        guard: tempfile::TempDir,
        /// The path of the `package.json` inside the temporary directory.
        path: Utf8PathBuf,
    }

    fn manifest(contents: &str) -> ManifestFixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(dir.path().join("package.json")).expect("utf8 path");
        std::fs::write(&path, contents).expect("write");
        ManifestFixture { guard: dir, path }
    }

    #[test]
    fn declared_ranges_find_across_fields_and_report_absence() {
        let ManifestFixture {
            guard: _guard,
            path,
        } = manifest(
            r#"{ "dependencies": { "nanoid": "^3.0.0" }, "devDependencies": { "vitest": "~1.2.0" } }"#,
        );
        assert_eq!(declared_ranges(&path, "nanoid").expect("read"), ["^3.0.0"]);
        assert_eq!(declared_ranges(&path, "vitest").expect("read"), ["~1.2.0"]);
        assert_eq!(
            declared_ranges(&path, "absent").expect("read"),
            [] as [String; 0]
        );
    }

    #[test]
    fn declared_ranges_on_missing_manifest_are_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(dir.path().join("nope.json")).expect("utf8 path");
        assert_eq!(
            declared_ranges(&path, "nanoid").expect("read"),
            [] as [String; 0]
        );
    }

    /// Every install field declaring a name counts, protocol specifiers included, while the
    /// published peer contract counts only when no install field declares the name.
    #[test]
    fn declared_ranges_read_every_install_field_and_fall_back_to_the_peer() {
        let ManifestFixture {
            guard: _guard,
            path,
        } = manifest(indoc::indoc! {r#"{
            "dependencies": { "dep": "^20.11.1", "peer-only": "^1.0.0" },
            "devDependencies": { "dep": ">=20 <21" },
            "optionalDependencies": { "dep": "catalog:" },
            "peerDependencies": { "dep": ">=19", "contract": "^2.0.0" }
        }"#});

        assert_eq!(
            declared_ranges(&path, "dep").expect("read"),
            ["^20.11.1", ">=20 <21", "catalog:"],
            "each install field in field order; the peer contract beside them does not count"
        );
        assert_eq!(
            declared_ranges(&path, "contract").expect("read"),
            ["^2.0.0"],
            "a name only the peer contract declares falls back to it"
        );
    }

    /// A bound in `devDependencies` caps the target beside a caret in `dependencies` of the same
    /// manifest.
    #[test]
    fn declared_bound_reads_a_bound_in_a_second_install_field() -> color_eyre::eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| color_eyre::eyre::eyre!("non-UTF-8 temp dir {}", path.display()))?;
        std::fs::write(
            root.join("package.json"),
            indoc::indoc! {r#"{
                "dependencies": { "happy-dom": "^20.11.1" },
                "devDependencies": { "happy-dom": ">=20 <21" }
            }"#},
        )?;

        assert_eq!(
            declared_bound(&root, &[], "happy-dom")?.as_deref(),
            Some(">=20 <21")
        );
        Ok(())
    }

    /// The first exact install-field pin that excludes the target is found in whichever declaring
    /// manifest and field holds it, while a pin equal to the target, a range, or a protocol
    /// specifier holds nothing.
    #[test]
    fn excluding_exact_pin_finds_a_pin_in_any_install_field() -> color_eyre::eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| color_eyre::eyre::eyre!("non-UTF-8 temp dir {}", path.display()))?;
        std::fs::create_dir_all(root.join("apps/a"))?;
        std::fs::write(
            root.join("apps/a/package.json"),
            indoc::indoc! {r#"{
                "dependencies": { "dep": "^20.11.1" },
                "optionalDependencies": { "dep": "=20.14.5" },
                "peerDependencies": { "dep": "20.14.4" }
            }"#},
        )?;
        let members = [member("a", "apps/a")];
        let pin = |target: &str| excluding_exact_pin(&root, &members, "dep", target);

        let held = pin("20.14.6").map_err(|unreadable| unreadable.error)?;
        assert_eq!(
            held,
            Some(ExcludingPin {
                manifest: "apps/a/package.json".to_string(),
                field: "optionalDependencies",
                range: "=20.14.5".to_string(),
            }),
            "the optional-field pin excludes the target; the peer contract is never a pin to hold"
        );
        assert_eq!(
            pin("20.14.5").map_err(|unreadable| unreadable.error)?,
            None,
            "a pin already at the target excludes nothing"
        );

        // A member without a manifest declares nothing, and an unparsable one is reported by path.
        let missing = [member("gone", "apps/gone")];
        assert_eq!(
            excluding_exact_pin(&root, &missing, "dep", "20.14.6")
                .map_err(|unreadable| unreadable.error)?,
            None
        );
        std::fs::write(root.join("apps/a/package.json"), "{ not json")?;
        let Err(unreadable) = pin("20.14.6") else {
            color_eyre::eyre::bail!("an unparsable manifest must not rule a pin out");
        };
        assert_eq!(unreadable.manifest, "apps/a/package.json");
        Ok(())
    }

    fn member(name: &str, path: &str) -> MemberRef {
        MemberRef {
            name: name.to_string(),
            path: path.to_string(),
        }
    }

    #[test]
    fn declared_bound_uses_the_strictest_declaring_member() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 root");
        std::fs::create_dir_all(root.join("apps/a")).expect("mkdir a");
        std::fs::create_dir_all(root.join("apps/b")).expect("mkdir b");
        std::fs::write(
            root.join("apps/a/package.json"),
            r#"{ "dependencies": { "typescript": ">=5 <7" } }"#,
        )
        .expect("write a");
        std::fs::write(
            root.join("apps/b/package.json"),
            r#"{ "dependencies": { "typescript": ">=5 <6" } }"#,
        )
        .expect("write b");

        let bound = declared_bound(
            &root,
            &[member("a", "apps/a"), member("b", "apps/b")],
            "typescript",
        )
        .expect("read bounds");

        assert_eq!(bound.as_deref(), Some(">=5 <6"));
    }

    /// An explicit bound in one importer caps a `--major` target at planning even when another
    /// importer spells a plain caret the ceiling widen could carry, so the widen never sees it.
    #[test]
    fn an_explicit_bound_beside_a_caret_caps_the_major_target() -> color_eyre::eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| color_eyre::eyre::eyre!("non-UTF-8 temp dir {}", path.display()))?;
        std::fs::create_dir_all(root.join("apps/a"))?;
        std::fs::create_dir_all(root.join("apps/b"))?;
        std::fs::write(
            root.join("apps/a/package.json"),
            r#"{ "devDependencies": { "happy-dom": "^20.11.1" } }"#,
        )?;
        std::fs::write(
            root.join("apps/b/package.json"),
            r#"{ "devDependencies": { "happy-dom": ">=20 <21" } }"#,
        )?;

        let bound = declared_bound(
            &root,
            &[member("a", "apps/a"), member("b", "apps/b")],
            "happy-dom",
        )?;

        // The planner marks every release outside this bound beyond it.
        assert_eq!(bound.as_deref(), Some(">=20 <21"));
        assert!(!crate::version::version_in_range(">=20 <21", "21.0.4"));
        assert!(crate::version::version_in_range(">=20 <21", "20.14.6"));
        Ok(())
    }

    #[test]
    fn install_ranges_read_every_install_field() -> color_eyre::eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| color_eyre::eyre::eyre!("non-UTF-8 temp dir {}", path.display()))?;
        let manifest = root.join("package.json");
        std::fs::write(
            &manifest,
            indoc::indoc! {r#"{
                "dependencies": { "dep": "^20.11.1" },
                "devDependencies": { "dep": "20.14.5" },
                "optionalDependencies": { "dep": "catalog:" },
                "peerDependencies": { "dep": ">=20" }
            }"#},
        )?;

        // The widen rewrites every install field, so each counts; a protocol specifier is never
        // rewritten and a published peer contract is never widened.
        assert_eq!(
            install_ranges(&manifest, "dep")?,
            vec!["^20.11.1".to_string(), "20.14.5".to_string()]
        );
        assert!(install_ranges(&root.join("absent.json"), "dep").is_err());
        Ok(())
    }

    /// A widen rewrites what the package installs and nothing else. `peerDependencies` states what
    /// the package requires *of its consumers*, and [`bump_range`] shifts rather than only loosens,
    /// so rewriting it would drop supported consumers as a side effect of moving a lock pin.
    #[test]
    fn widen_leaves_published_peer_contracts_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
        std::fs::write(
            root.join("package.json"),
            indoc::indoc! {r#"{
                "dependencies": { "chalk": "^5.6.0" },
                "devDependencies": { "vitest": "~1.2.0" },
                "optionalDependencies": { "fsevents": "^2.3.0" },
                "peerDependencies": { "chalk": ">=5.6.0 <5.6.2", "react": "^18.0.0" }
            }"#},
        )
        .expect("manifest");

        for (name, target) in [("chalk", "5.6.2"), ("react", "19.0.0")] {
            widen_in(&root, &[], name, target, RewriteMode::Always).expect("widen");
        }
        let after = std::fs::read_to_string(root.join("package.json")).expect("read");

        assert!(
            after.contains(r#""chalk": "^5.6.2""#),
            "the install declaration widens: {after}"
        );
        assert!(
            after.contains(r#""chalk": ">=5.6.0 <5.6.2""#),
            "the peer contract on the same package is untouched: {after}"
        );
        assert!(
            after.contains(r#""react": "^18.0.0""#),
            "a peer-only contract is untouched even with no install declaration: {after}"
        );
    }

    /// A protocol-form specifier is a reference, not a range: rewriting `catalog:` to `^19.2.0`
    /// would permanently sever the workspace-catalog indirection (and likewise a `workspace:` link
    /// or `npm:` alias) — in every mode, since a widen is a committed edit.
    #[test]
    fn widen_never_rewrites_protocol_specifiers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
        let before = indoc::indoc! {r#"{
            "dependencies": {
                "react": "catalog:",
                "vue": "catalog:vue3",
                "shared": "workspace:^",
                "renamed": "npm:actual@^1.0.0",
                "vendored": "file:../vendor/pkg",
                "chalk": "^4.0.0"
            }
        }"#};
        std::fs::write(root.join("package.json"), before).expect("manifest");

        for mode in [RewriteMode::Auto, RewriteMode::Always] {
            for name in ["react", "vue", "shared", "renamed", "vendored"] {
                let rewrite = widen_in(&root, &[], name, "99.0.0", mode).expect("widen");
                assert!(
                    rewrite.modified.is_empty(),
                    "{name} under {mode:?} must stay a protocol reference"
                );
            }
        }
        let after = std::fs::read_to_string(root.join("package.json")).expect("read");
        assert_eq!(after, before, "protocol specifiers survive byte-exactly");

        let rewrite = widen_in(&root, &[], "chalk", "5.6.2", RewriteMode::Auto).expect("widen");
        assert!(
            !rewrite.modified.is_empty(),
            "a plain semver range beside them still widens"
        );
    }

    /// Automatic widening preserves every compatible declaration even when another workspace
    /// member must cross its own range boundary.
    #[test]
    fn auto_widen_changes_only_incompatible_workspace_declarations() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 root");
        std::fs::create_dir_all(root.join("apps/a")).expect("mkdir a");
        let root_manifest = indoc::indoc! {r#"{
            "dependencies": { "chalk": ">=5 <7" }
        }"#};
        std::fs::write(root.join("package.json"), root_manifest).expect("root manifest");
        std::fs::write(
            root.join("apps/a/package.json"),
            r#"{ "dependencies": { "chalk": "^5.6.0" } }"#,
        )
        .expect("member manifest");

        let rewrite = widen_in(
            &root,
            &[member("a", "apps/a")],
            "chalk",
            "6.0.0",
            RewriteMode::Auto,
        )
        .expect("widen");

        assert_eq!(rewrite.modified, [Utf8PathBuf::from("apps/a/package.json")]);
        assert_eq!(
            std::fs::read_to_string(root.join("package.json")).expect("read root"),
            root_manifest,
            "the root already admits the target and remains byte-identical"
        );
        assert!(
            std::fs::read_to_string(root.join("apps/a/package.json"))
                .expect("read member")
                .contains(r#""chalk": "^6.0.0""#),
            "the incompatible member crosses to the authorized target range"
        );
    }

    #[test]
    fn bump_range_preserves_safe_operator_family() {
        assert_eq!(bump_range("^3.0.0", "5.0.0"), "^5.0.0");
        assert_eq!(bump_range("~3.0.0", "3.3.0"), "~3.3.0");
        assert_eq!(bump_range(">=3.0.0", "3.3.0"), ">=3.3.0");
        assert_eq!(bump_range(">3.0.0", "3.3.0"), ">=3.3.0");
        assert_eq!(bump_range("3.0.0", "3.3.0"), "3.3.0");
        assert_eq!(bump_range("<4.0.0", "5.0.0"), "^5.0.0");
        assert_eq!(bump_range(">=3 <4", "5.0.0"), "^5.0.0");
    }

    #[test]
    fn bump_range_strips_build_metadata_from_the_target() {
        // npm's semver ignores build metadata in range matching, so a resolved `1.2.3+build` must not
        // leak into the declared range — across every operator family. A prerelease is preserved.
        assert_eq!(bump_range("^3.0.0", "5.0.0+build.7"), "^5.0.0");
        // A prerelease tag containing an `x` is no wildcard, so the operator survives.
        assert_eq!(bump_range("~20.0.0-next.1", "21.0.0"), "~21.0.0");
        assert_eq!(bump_range("^1.x", "2.0.0"), "^2.0.0");
        assert_eq!(bump_range("~1.2.x", "2.0.0"), "^2.0.0");
        assert_eq!(bump_range("~3.0.0", "3.3.0+build.7"), "~3.3.0");
        assert_eq!(bump_range(">=3.0.0", "3.3.0+build.7"), ">=3.3.0");
        assert_eq!(bump_range(">3.0.0", "3.3.0+build.7"), ">=3.3.0");
        assert_eq!(bump_range("3.0.0", "3.3.0+build.7"), "3.3.0");
        assert_eq!(bump_range("<4.0.0", "5.0.0+build.7"), "^5.0.0");
        assert_eq!(bump_range("3.0.0", "2.0.0-rc1+build.5"), "2.0.0-rc1");
    }

    /// An exact pin in any node-semver spelling stays exact when rewritten, never a caret: a bare
    /// spelling becomes the bare target, an `=` spelling `=target`, the target's prerelease kept
    /// and its build metadata stripped.
    /// A pin already admitting the target keeps its spelling.
    #[test]
    fn bump_range_keeps_every_exact_pin_spelling_exact() {
        for (old, target, bumped) in [
            ("1.2.3", "1.3.0", "1.3.0"),
            ("v1.2.3", "1.3.0", "1.3.0"),
            ("=1.2.3", "1.3.0", "=1.3.0"),
            ("=v1.2.3", "1.3.0", "=1.3.0"),
            ("= v1.2.3", "1.3.0", "=1.3.0"),
            (" =  v1.2.3 ", "1.3.0", "=1.3.0"),
            ("v1.2.3", "2.0.0-rc.1+build.5", "2.0.0-rc.1"),
            ("= v1.2.3", "1.3.0+build.7", "=1.3.0"),
            ("v1.0.0-rc.1", "1.0.0", "1.0.0"),
            ("v1.2.3", "1.2.2", "1.2.2"),
            ("v1.2.3", "1.2.3", "v1.2.3"),
            ("= v1.2.3", "1.2.3+build.7", "= v1.2.3"),
            ("v1.2.3+build.1", "1.2.3", "v1.2.3+build.1"),
        ] {
            assert_eq!(bump_range(old, target), bumped, "{old} -> {target}");
        }
        // Operator-led `v` forms are no exact pin and keep the conservative caret fallback.
        assert_eq!(bump_range("^v1.2.3", "1.3.0"), "^1.3.0");
        assert_eq!(bump_range(">= v1.2.3", "1.3.0"), "^1.3.0");
    }

    /// A prefixed or spaced exact pin is found, discovered as a protected pin, and widened like a
    /// bare one: held when it excludes the target, kept verbatim under Auto when it admits it, and
    /// rewritten exact under Always.
    #[test]
    fn prefixed_exact_pins_are_found_and_widened_as_exact() -> color_eyre::eyre::Result<()> {
        for (spelling, rewritten) in [("v", ""), ("=v", "="), ("= v", "=")] {
            let dir = tempfile::tempdir()?;
            let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
                .map_err(|path| color_eyre::eyre::eyre!("non-UTF-8 temp dir {}", path.display()))?;
            let content = indoc::formatdoc! {r#"
                {{
                  "dependencies": {{ "dep": "^20.11.1" }},
                  "devDependencies": {{ "dep": "{spelling}20.14.5" }},
                  "optionalDependencies": {{ "opt": "{spelling}1.0.0" }},
                  "peerDependencies": {{ "peer": "{spelling}2.0.0" }}
                }}
            "#};
            std::fs::write(root.join("package.json"), &content)?;
            let pin = format!("{spelling}20.14.5");

            assert_eq!(
                excluding_exact_pin(&root, &[], "dep", "20.14.6")
                    .map_err(|unreadable| unreadable.error)?,
                Some(ExcludingPin {
                    manifest: "package.json".to_string(),
                    field: "devDependencies",
                    range: pin.clone(),
                }),
                "{spelling}"
            );
            assert_eq!(
                excluding_exact_pin(&root, &[], "dep", "20.14.5")
                    .map_err(|unreadable| unreadable.error)?,
                None,
                "{spelling}: a pin at the target excludes nothing"
            );
            let declared: Vec<(&str, String, String)> = exact_install_declarations(
                ".",
                &content,
                <crate::lock::Npm as crate::lock::NodeLock>::install_pin,
            )?
            .into_iter()
            .map(|ExactDeclaration { key, pin }| (key.field, key.dependency, pin))
            .collect();
            assert_eq!(
                declared,
                [
                    ("devDependencies", "dep".to_string(), pin.clone()),
                    (
                        "optionalDependencies",
                        "opt".to_string(),
                        format!("{spelling}1.0.0")
                    ),
                ],
                "{spelling}: install pins only, the peer contract aside"
            );
            assert_eq!(
                declared_ranges(&root.join("package.json"), "dep")?,
                ["^20.11.1".to_string(), pin.clone()],
                "{spelling}: declarations keep their spelling"
            );

            let auto = widen_in(&root, &[], "dep", "20.14.5", RewriteMode::Auto)?;
            assert!(auto.rewritten.is_empty(), "{spelling}");
            assert_eq!(std::fs::read_to_string(root.join("package.json"))?, content);

            let always = widen_in(&root, &[], "dep", "20.14.6", RewriteMode::Always)?;
            let replacements: Vec<(&str, &str)> = always
                .rewritten
                .iter()
                .map(|declaration| (declaration.key.field, declaration.replacement.as_str()))
                .collect();
            let exact = format!("{rewritten}20.14.6");
            assert_eq!(
                replacements,
                [
                    ("dependencies", "^20.14.6"),
                    ("devDependencies", exact.as_str())
                ],
                "{spelling}"
            );
        }
        Ok(())
    }

    /// The root manifest is an owner only when the root importer is attributed: with members
    /// present it is exactly the members' manifests, without any it is the root alone.
    #[test]
    fn manifest_rels_include_the_root_only_when_attributed() {
        let member = |path: &str| MemberRef {
            name: path.to_string(),
            path: path.to_string(),
        };
        assert_eq!(manifest_rels(&[]), vec![Utf8PathBuf::from("package.json")]);
        assert_eq!(
            manifest_rels(&[member("apps/a")]),
            vec![Utf8PathBuf::from("apps/a/package.json")]
        );
        assert_eq!(
            manifest_rels(&[member("."), member("apps/a"), member("apps/a")]),
            vec![
                Utf8PathBuf::from("package.json"),
                Utf8PathBuf::from("apps/a/package.json")
            ]
        );
    }

    #[test]
    fn widen_constraints_rewrites_declaring_members_without_reformatting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 root");
        std::fs::create_dir_all(root.join("apps/a")).expect("mkdir a");
        std::fs::create_dir_all(root.join("apps/b")).expect("mkdir b");
        std::fs::write(
            root.join("package.json"),
            indoc! {r#"
            {
              "name": "root"
            }
        "#},
        )
        .expect("root manifest");
        std::fs::write(
            root.join("apps/a/package.json"),
            indoc! {r#"
                {
                  "name": "a",
                  "scripts": { "show": "nanoid@^3.0.0" },
                  "dependencies": { "nanoid": "^3.0.0", "left-pad": "~1.0.0" }
                }
            "#},
        )
        .expect("manifest a");
        std::fs::write(
            root.join("apps/b/package.json"),
            indoc! {r#"
                {
                  "name": "b",
                  "devDependencies": {
                    "nanoid" : "<4.0.0"
                  }
                }
            "#},
        )
        .expect("manifest b");

        let rewrite = widen_in(
            &root,
            &[member("a", "apps/a"), member("b", "apps/b")],
            "nanoid",
            "5.0.0",
            RewriteMode::Always,
        )
        .expect("widen");

        assert_eq!(
            rewrite.modified,
            vec![
                Utf8PathBuf::from("apps/a/package.json"),
                Utf8PathBuf::from("apps/b/package.json")
            ]
        );
        let a = std::fs::read_to_string(root.join("apps/a/package.json")).expect("read a");
        assert!(a.contains(r#""nanoid": "^5.0.0""#), "{a}");
        assert!(a.contains(r#""show": "nanoid@^3.0.0""#), "{a}");
        assert!(a.contains(r#""left-pad": "~1.0.0""#), "{a}");
        let b = std::fs::read_to_string(root.join("apps/b/package.json")).expect("read b");
        assert!(b.contains(r#""nanoid" : "^5.0.0""#), "{b}");
        let root_after = std::fs::read_to_string(root.join("package.json")).expect("read root");
        assert_eq!(
            root_after,
            indoc! {r#"
            {
              "name": "root"
            }
        "#}
        );
    }
}
