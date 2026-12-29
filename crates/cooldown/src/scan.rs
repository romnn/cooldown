//! Gitignore-aware project-root discovery shared by the tool adapters' `detect`.
//!
//! Each adapter declares one marker filename (`Cargo.toml`, `uv.lock`, `go.mod`).
//! The shared walk descends from a root, skips excluded inputs, and collects every adapter's marker
//! set in one traversal.
//! Centralizing it here keeps `.gitignore`, exclude, and workspace-root policy consistent.

use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::config::{
    compile_folder_globset, compile_hidden_globset, compile_package_globset,
};
use cooldown_core::{CoreError, ProjectMarker};
use globset::GlobSet;
use ignore::WalkBuilder;
use std::collections::BTreeSet;

/// Find every directory under `root` that directly contains a file named `marker`.
///
/// - `respect_gitignore`: when true (the default), ignore files (`.gitignore`, `.git/info/exclude`,
///   the global gitignore, and ripgrep's `.ignore`/`.rgignore`) prune which *directories* are
///   walked — skipping `target/`, vendored, generated, and cache trees (correct, and faster since
///   those often-huge trees are never descended).
///   The marker is matched per *directory*, not by the
///   walk yielding the marker file, so the rule is: a marker inside an ignored directory is skipped
///   (a stray `uv.lock` in a generated folder is not a project), but a marker file that is itself
///   ignored at the file level is still detected — libraries routinely `.gitignore` their
///   `Cargo.lock`, and that must not make the project disappear.
/// - `exclude`: extra directory globs that are never scanned, in addition to gitignore, with
///   `.gitignore` semantics (see [`compile_folder_globset`]): a bare name (`"target"`, trailing
///   slash optional) prunes that directory at any depth, a leading slash (`"/build"`) anchors to
///   `root`, and an interior slash (`"third_party/grammars"`) is a root-relative path.
///   `**` is
///   supported.
/// - `topmost_only`: when true, a match's descendants are not reported.
///   A `Cargo.toml`/`uv.lock`
///   marks a workspace root that already owns its members, so nested markers below it are skipped.
///
/// Hidden directories (dotfiles such as `.git`, `.venv`) are skipped unless the selection lies
/// in or below one, or `include-hidden` names them (see [`WalkPolicy`]).
/// Unreadable directories are skipped rather than failing the whole scan.
///
/// # Errors
///
/// Returns [`CoreError::Config`] if an `exclude` entry is not a valid glob.
#[cfg(test)]
pub fn find_marker_dirs(
    root: &Utf8Path,
    marker: &str,
    respect_gitignore: bool,
    exclude: &[String],
    topmost_only: bool,
) -> Result<Vec<Utf8PathBuf>, CoreError> {
    Ok(scan_marker_dirs(root, marker, respect_gitignore, exclude, topmost_only)?.primary)
}

/// The marked directories found for one adapter during one repository traversal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectMarkerDirs {
    /// The detected project roots.
    pub(crate) primary: Vec<Utf8PathBuf>,
    /// Marked directories dropped by the topmost-only rule for sitting below another primary root.
    /// Kept so the orchestrator can appeal them to the adapter's `nested_root_escapes` — a nested
    /// directory the enclosing workspace does not own (it declares its own workspace, or the
    /// enclosing root excludes it) is a project of its own. Empty for markers without the
    /// topmost-only rule.
    pub(crate) nested: Vec<Utf8PathBuf>,
}

/// Finds an adapter's marked directories during one filesystem traversal.
///
/// # Errors
///
/// Returns [`CoreError::Config`] if an `exclude` entry is not a valid glob.
#[cfg(test)]
pub(crate) fn find_project_marker_dirs(
    root: &Utf8Path,
    marker: ProjectMarker,
    respect_gitignore: bool,
    exclude: &[String],
) -> Result<ProjectMarkerDirs, CoreError> {
    scan_marker_dirs(
        root,
        marker.marker,
        respect_gitignore,
        exclude,
        marker.workspace_root,
    )
}

/// Which directories one marker walk may enter.
#[derive(Clone, Copy)]
pub(crate) struct WalkPolicy<'a> {
    /// Honor `.gitignore`/`.ignore` files (the default); off, only the exclude globs prune.
    pub(crate) respect_gitignore: bool,
    /// `exclude-folders` globs with `.gitignore` semantics (see [`compile_folder_globset`]).
    pub(crate) exclude: &'a [String],
    /// `include-hidden` globs, with the same semantics (see [`compile_hidden_globset`]): a
    /// dot-directory they match is walked like any other directory.
    ///
    /// Each dot-directory is matched on its own path, so one nested inside an included directory
    /// (`.agents/hooks/.venv`) stays pruned unless a glob matches it too.
    /// `.git` is never entered through this list, whatever the globs match, and the exclude globs
    /// still prune an included directory and anything below it.
    pub(crate) include_hidden: &'a [String],
    /// A directory under the root the invocation named explicitly (`-C`/`--dir`, or its own
    /// working directory below the scan root).
    ///
    /// The walk always enters it and the ancestors leading to it, hidden or excluded as they may
    /// be: the excludes trim the default scan, and naming a path outranks a glob.
    /// Inside an excluded ancestor entered only for that reason, the walk stays on the path to
    /// the selection and within the selection's own subtree, so lifting an ancestor never brings
    /// back the siblings the exclude meant to prune.
    /// Excludes below the selection apply as usual.
    /// Gitignore rules are not lifted (that is `--no-gitignore`), but a selection they hide is
    /// reported as an error instead of yielding an empty scan.
    pub(crate) selected: Option<&'a Utf8Path>,
}

/// Finds several adapters' marker sets during one filesystem traversal.
///
/// Every detection must use the same [`WalkPolicy`].
/// Results preserve the input order.
///
/// # Errors
///
/// Returns [`CoreError::Config`] if an exclude entry is not a valid glob, or if the walk never
/// reached the selected directory (a gitignore rule hides it, or it is unreadable).
pub(crate) fn find_project_marker_dirs_batch(
    root: &Utf8Path,
    markers: &[ProjectMarker],
    policy: WalkPolicy<'_>,
) -> Result<Vec<ProjectMarkerDirs>, CoreError> {
    let scans = markers
        .iter()
        .map(|marker| MarkerScan {
            marker: marker.marker,
            topmost_only: marker.workspace_root,
        })
        .collect::<Vec<_>>();
    scan_marker_groups(root, &scans, policy)
}

#[derive(Clone, Copy)]
struct MarkerScan<'a> {
    marker: &'a str,
    topmost_only: bool,
}

#[cfg(test)]
fn scan_marker_dirs(
    root: &Utf8Path,
    marker: &str,
    respect_gitignore: bool,
    exclude: &[String],
    topmost_only: bool,
) -> Result<ProjectMarkerDirs, CoreError> {
    let scan = MarkerScan {
        marker,
        topmost_only,
    };
    scan_marker_groups(
        root,
        &[scan],
        WalkPolicy {
            respect_gitignore,
            exclude,
            include_hidden: &[],
            selected: None,
        },
    )?
    .into_iter()
    .next()
    .ok_or_else(|| CoreError::System("marker scan produced no result".to_string()))
}

/// The directory filter of one scan walk.
///
/// Files always pass because the markers are matched per walked directory, never as yielded
/// files.
/// Hidden directories are pruned unless they lie on the spine, the selected directory and every
/// ancestor the walk must enter to reach it, or `include-hidden` matches them.
/// Excluded directories follow the same rule as a workspace member (see
/// [`FolderExcludeSet::excludes_path`]): on the spine and below the selection a glob matching at
/// or above the selection never counts, while beside the spine every glob counts, so a lifted
/// ancestor's other children stay pruned.
struct DirFilter {
    root: Utf8PathBuf,
    excludes: FolderExcludeSet,
    include_hidden: GlobSet,
    /// The selection relative to `root`.
    selected: Option<Utf8PathBuf>,
}

impl DirFilter {
    fn admits(&self, entry: &ignore::DirEntry) -> bool {
        // Only directories are pruned; files always pass so we can match the marker on them.
        if entry.file_type().is_none_or(|t| !t.is_dir()) {
            return true;
        }
        let Some(path) = Utf8Path::from_path(entry.path()) else {
            return true;
        };
        let Ok(rel) = path.strip_prefix(&self.root) else {
            return true;
        };
        if rel.as_str().is_empty() {
            return true;
        }
        let selected = self.selected.as_deref();
        // The spine is the selection and every ancestor the walk must enter to reach it.
        let on_spine = selected.is_some_and(|selected| selected.starts_with(rel));
        // A package manager's fetched or built tree is never a project, gitignored or not, and a
        // selection inside one is refused before the walk starts.
        if is_managed_tree(path) {
            return false;
        }
        // Dot-directories (`.git`, `.venv`) are never scanned unless the invocation named one, or
        // a path through one, or `include-hidden` matches this very directory.
        if is_hidden(path) && !on_spine && !self.includes_hidden(rel) {
            return false;
        }
        // Naming a directory outranks a glob that would prune it or a directory above it, so the
        // globs are lifted on the spine and below the selection; beside the spine nothing is
        // lifted, which keeps a lifted ancestor's other children pruned (a broken config in one
        // of them must not fail a run that never asked for it).
        let lifted = selected.filter(|selected| on_spine || rel.starts_with(selected));
        if self.excludes.excludes_path(rel, lifted) {
            return false;
        }
        if on_spine && self.excludes.excludes_path(rel, None) {
            tracing::debug!(dir = %path, "entering an excluded directory on the selected path");
        }
        true
    }

    /// Whether `include-hidden` opts the dot-directory at `rel` into the walk.
    /// `.git` never is: a broad glob like `.*` must not walk the object store.
    fn includes_hidden(&self, rel: &Utf8Path) -> bool {
        !self.include_hidden.is_empty()
            && rel.file_name() != Some(".git")
            && self.include_hidden.is_match(rel.as_std_path())
    }
}

fn scan_marker_groups(
    root: &Utf8Path,
    scans: &[MarkerScan<'_>],
    policy: WalkPolicy<'_>,
) -> Result<Vec<ProjectMarkerDirs>, CoreError> {
    let excludes = FolderExcludeSet::compile(policy.exclude)?;
    let include_hidden = compile_hidden_globset(policy.include_hidden)?;
    // A selection outside the root has nothing to lift and nothing to reach.
    let selected = policy
        .selected
        .filter(|selected| selected.starts_with(root))
        .map(Utf8Path::to_owned);
    let respect_gitignore = policy.respect_gitignore;
    let markers = scans
        .iter()
        .map(|scan| scan.marker)
        .collect::<BTreeSet<_>>();

    let mut builder = WalkBuilder::new(root);
    builder
        // Hidden directories are pruned in `filter_entry` below, where the selection and
        // `include-hidden` can lift the rule, rather than by the walker, which offers no exception.
        .hidden(false)
        .git_ignore(respect_gitignore)
        .git_global(respect_gitignore)
        .git_exclude(respect_gitignore)
        .parents(respect_gitignore)
        // `.ignore`/`.rgignore` (ripgrep's files) prune directories too.
        // Their file-level lock
        // patterns (repos routinely add `**/*.lock` to cut search noise) are harmless here because
        // we test the marker per *directory* below rather than trusting the walk to yield the
        // marker file — so a directory entry like `testdata/` still prunes, but a hidden marker
        // file inside a walked directory is never missed.
        .ignore(respect_gitignore)
        .require_git(true);
    let filter = DirFilter {
        root: root.to_owned(),
        excludes,
        include_hidden,
        selected: selected
            .as_deref()
            .and_then(|selected| selected.strip_prefix(root).ok())
            .map(Utf8Path::to_owned),
    };
    builder.filter_entry(move |entry| filter.admits(entry));

    let mut found = scans
        .iter()
        .map(|_| ProjectMarkerDirs {
            primary: Vec::new(),
            nested: Vec::new(),
        })
        .collect::<Vec<_>>();
    let mut reached_selected = false;
    for result in builder.build() {
        let entry = match result {
            Ok(entry) => entry,
            Err(e) => {
                tracing::debug!(error = %e, "skipping unreadable path during scan");
                continue;
            }
        };
        // Test the marker against each walked *directory* rather than looking for the marker as a
        // yielded file. gitignore then prunes only which directories we descend into (skipping
        // `target/`, vendored, and cache trees); a project whose marker file is itself
        // gitignored — common for libraries that don't commit `Cargo.lock` — is still detected.
        if entry.file_type().is_some_and(|t| t.is_dir())
            && let Some(dir) = Utf8Path::from_path(entry.path())
        {
            if selected.as_deref() == Some(dir) {
                reached_selected = true;
            }
            let present = present_markers(dir, &markers);
            for (scan, result) in scans.iter().zip(&mut found) {
                if present.contains(scan.marker) {
                    result.primary.push(dir.to_owned());
                }
            }
        }
    }

    // The excludes and hidden-directory rule were lifted along the selected path, so a
    // selection the walk still never reached sits under a gitignore rule (or an unreadable
    // directory); say so instead of returning an empty scan the run would report as clean.
    if let Some(selected) = &selected
        && !reached_selected
    {
        let selected = selected.strip_prefix(root).unwrap_or(selected);
        return Err(CoreError::Config(if respect_gitignore {
            format!(
                "{selected} was not scanned: a .gitignore/.ignore rule ignores it or a directory \
                 above it; pass --no-gitignore to scan ignored directories"
            )
        } else {
            format!("{selected} was not scanned: it or a directory above it could not be read")
        }));
    }

    for (scan, result) in scans.iter().zip(&mut found) {
        result.primary.sort();
        result.primary.dedup();
        if scan.topmost_only {
            let (topmost, nested) = split_topmost(std::mem::take(&mut result.primary));
            result.primary = topmost;
            result.nested = nested;
        }
    }
    Ok(found)
}

/// Finds reserved recovery artifact names without applying normal project-discovery ignore policy.
///
/// Hidden and gitignored projects remain visible because recovery must follow durable ownership
/// evidence rather than the current discovery configuration.
/// Known metadata, dependency, build, and cache trees are pruned to keep a repository-root safety
/// scan bounded.
/// Unreadable entries are skipped rather than failing the scan, matching the marker walks the same
/// discovery pairs this with: one unreadable subtree (a root-owned volume mount) must not block
/// recovering every project the walk *can* see, and recovery inside a subtree this process cannot
/// read could not have proceeded anyway. The skip is only partially fail-closed, though: an
/// interrupted project behind the unreadable subtree is rediscovered through its recovery
/// authority anchor only when it shares the scan root's git common directory — a nested git
/// repository or submodule inside that subtree anchors under its own git directory, and orphan
/// artifacts with no anchor at all have nothing outside the subtree pointing at them. Both shapes
/// escape silently, so every skipped path is returned as a warning for the caller to surface.
pub(crate) fn find_recovery_artifact_dirs(
    root: &Utf8Path,
    is_artifact: impl Fn(&str) -> bool,
) -> RecoveryArtifactScan {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .parents(false)
        .ignore(false)
        .require_git(false)
        .filter_entry(|entry| {
            if entry.depth() == 0 || entry.file_type().is_none_or(|kind| !kind.is_dir()) {
                return true;
            }
            !matches!(
                entry.file_name().to_str(),
                Some(
                    ".git"
                        | ".hg"
                        | ".svn"
                        | ".cache"
                        | ".venv"
                        | "node_modules"
                        | "target"
                        | "vendor"
                )
            )
        });
    let mut dirs = Vec::new();
    let mut skipped_unreadable = Vec::new();
    for result in builder.build() {
        let entry = match result {
            Ok(entry) => entry,
            Err(error) => {
                // The walker's error display names the offending path when it is known; keep the
                // scan root as the fallback context for the rare pathless failure.
                skipped_unreadable.push(format!(
                    "recovery artifact scan under {root} skipped an unreadable path: {error}"
                ));
                continue;
            }
        };
        let Some(name) = entry.file_name().to_str() else {
            continue;
        };
        if is_artifact(name)
            && let Some(parent) = entry.path().parent().and_then(Utf8Path::from_path)
        {
            dirs.push(parent.to_owned());
        }
    }
    dirs.sort();
    dirs.dedup();
    RecoveryArtifactScan {
        dirs,
        skipped_unreadable,
    }
}

/// The outcome of [`find_recovery_artifact_dirs`]: the artifact-owning directories plus the
/// unreadable paths the walk had to skip (see the function's fail-closed caveats).
pub(crate) struct RecoveryArtifactScan {
    /// Directories that directly contain a reserved recovery artifact name.
    pub(crate) dirs: Vec<Utf8PathBuf>,
    /// One preformatted message per skipped unreadable path; the caller surfaces them (recovery
    /// reports them as user-visible warnings) rather than losing them to a debug trace.
    pub(crate) skipped_unreadable: Vec<String>,
}

fn present_markers<'a>(dir: &Utf8Path, markers: &BTreeSet<&'a str>) -> BTreeSet<&'a str> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::debug!(%error, %dir, "skipping unreadable directory markers");
            return BTreeSet::new();
        }
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let marker = markers.get(name).copied()?;
            let kind = entry.file_type().ok()?;
            if kind.is_file()
                || (kind.is_symlink()
                    && std::fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_file()))
            {
                Some(marker)
            } else {
                None
            }
        })
        .collect()
}

/// Whether `dir` is a tree a package manager fetches dependencies or builds into, whose copies of
/// other projects' manifests and locks are never the user's own projects.
///
/// Each rule needs the evidence that the tool owns the directory, such as the `mix.exs` beside
/// Mix's `deps`, so an authored directory of the same name is still scanned.
/// A relocated tree (a custom Mix `deps_path`, `CARGO_TARGET_DIR`) is not recognized.
pub(crate) fn is_managed_tree(dir: &Utf8Path) -> bool {
    let (Some(name), Some(parent)) = (dir.file_name(), dir.parent()) else {
        return false;
    };
    match name {
        "node_modules" => true,
        // Mix fetches into `deps` and builds into `_build`, an umbrella's included.
        "deps" | "_build" => parent.join("mix.exs").is_file(),
        // `cargo package` unpacks each crate it packages, manifest and lock included.
        "package" => is_held(parent, "target", &["Cargo.toml"]),
        // A Maven build can unpack dependencies, `pom.xml` and all, under `target/dependency`.
        "dependency" => is_held(parent, "target", &["pom.xml"]),
        _ => is_vendored(dir),
    }
}

/// Whether `dir` holds dependencies that a tool copied into the project's `vendor` directory.
pub(crate) fn is_vendored(dir: &Utf8Path) -> bool {
    let (Some(name), Some(parent)) = (dir.file_name(), dir.parent()) else {
        return false;
    };
    match name {
        // `go mod vendor` and `go work vendor` record what they copied in `modules.txt`.
        "vendor" => dir.join("modules.txt").is_file(),
        // Bundler installs gems into `vendor/bundle` and caches them, Git sources included, in
        // `vendor/cache`; a gem can ship its own `Gemfile.lock`.
        "bundle" | "cache" => is_held(parent, "vendor", &["Gemfile", "gems.rb"]),
        _ => false,
    }
}

/// Whether `parent` is a `holder` directory beside one of `manifests`.
fn is_held(parent: &Utf8Path, holder: &str, manifests: &[&str]) -> bool {
    parent.file_name() == Some(holder)
        && parent.parent().is_some_and(|owner| {
            manifests
                .iter()
                .any(|manifest| owner.join(manifest).is_file())
        })
}

/// Whether `path` (a directory) is excluded, matching its path relative to `root` against the
/// folder globset.
/// Matching the relative path (rather than the bare name) is what lets a leading
/// slash anchor to the root: a bare name still prunes at any depth because
/// [`compile_folder_globset`] gives it the `**/` variant.
/// Whether `path` names a dot-directory (`.git`, `.venv`).
fn is_hidden(path: &Utf8Path) -> bool {
    path.file_name().is_some_and(|name| name.starts_with('.'))
}

/// Split the set into topmost directories and those with an ancestor already in the set (sorted
/// input puts ancestors first).
fn split_topmost(dirs: Vec<Utf8PathBuf>) -> (Vec<Utf8PathBuf>, Vec<Utf8PathBuf>) {
    let mut kept: Vec<Utf8PathBuf> = Vec::new();
    let mut nested: Vec<Utf8PathBuf> = Vec::new();
    for dir in dirs {
        if kept.iter().any(|root| dir.starts_with(root)) {
            nested.push(dir);
        } else {
            kept.push(dir);
        }
    }
    (kept, nested)
}

/// `exclude-folders` compiled for filtering workspace members by *location*.
/// A member is excluded
/// when its path — or any ancestor, so `packages/ts/globex` also excludes `packages/ts/globex/api` —
/// matches a folder glob (`.gitignore` semantics; see [`compile_folder_globset`]).
#[derive(Debug, Clone)]
pub(crate) struct FolderExcludeSet(GlobSet);

impl Default for FolderExcludeSet {
    /// The empty set, which excludes nothing.
    fn default() -> Self {
        Self(GlobSet::empty())
    }
}

impl FolderExcludeSet {
    /// Compile the folder-exclude globs (an empty set matches nothing).
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Config`] if a glob is invalid.
    pub(crate) fn compile(patterns: &[String]) -> Result<Self, CoreError> {
        Ok(Self(compile_folder_globset(patterns)?))
    }

    /// Whether a member living at `path` (or under an excluded ancestor) is excluded.
    /// Directories at or above `lifted` never count: the invocation named that directory, which
    /// outranks a glob, and the scan walk lifted the same globs to reach it.
    #[must_use]
    pub(crate) fn excludes_path(&self, path: &Utf8Path, lifted: Option<&Utf8Path>) -> bool {
        if self.0.is_empty() {
            return false;
        }
        path.ancestors()
            .take_while(|ancestor| !lifted.is_some_and(|lifted| lifted.starts_with(ancestor)))
            .any(|ancestor| {
                !ancestor.as_str().is_empty() && self.0.is_match(ancestor.as_std_path())
            })
    }
}

/// `exclude-packages` compiled for filtering workspace members by *package name*.
/// A scoped glob like
/// `@globex/*` excludes every `@globex/...` member regardless of where it lives in the tree (see
/// [`compile_package_globset`]).
#[derive(Debug, Clone)]
pub(crate) struct PackageExcludeSet(GlobSet);

impl Default for PackageExcludeSet {
    /// The empty set, which excludes nothing.
    fn default() -> Self {
        Self(GlobSet::empty())
    }
}

impl PackageExcludeSet {
    /// Compile the package-exclude globs (an empty set matches nothing).
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Config`] if a glob is invalid.
    pub(crate) fn compile(patterns: &[String]) -> Result<Self, CoreError> {
        Ok(Self(compile_package_globset(patterns)?))
    }

    /// Whether a member with package `name` is excluded.
    #[must_use]
    pub(crate) fn excludes_name(&self, name: &str) -> bool {
        !self.0.is_empty() && self.0.is_match(std::path::Path::new(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;

    fn utf8(p: &std::path::Path) -> Utf8PathBuf {
        Utf8PathBuf::from_path_buf(p.to_path_buf()).expect("utf8 path")
    }

    #[test]
    fn folder_exclude_set_matches_member_by_path_prefix() {
        let set = FolderExcludeSet::compile(&["packages/ts/globex".to_string()]).expect("compile");
        // A path under an excluded directory is excluded (ancestor match).
        assert!(set.excludes_path(Utf8Path::new("packages/ts/globex/api"), None));
        assert!(set.excludes_path(Utf8Path::new("packages/ts/globex"), None));
        // A sibling path is kept.
        assert!(!set.excludes_path(Utf8Path::new("apps/admin"), None));
        // The root importer (`.`) is never matched by a sub-path exclude.
        assert!(!set.excludes_path(Utf8Path::new("."), None));
    }

    /// Selecting a directory lifts the globs at and above it, but not below it.
    #[test]
    fn folder_exclude_set_lifts_the_selection_and_its_ancestors() {
        let set = FolderExcludeSet::compile(&["incubator".to_string(), "lab".to_string()])
            .expect("compile");
        let selected = Some(Utf8Path::new("incubator"));
        // The selection itself, and a member below it whose only excluded ancestor is the
        // selection, are kept.
        assert!(!set.excludes_path(Utf8Path::new("incubator"), selected));
        assert!(!set.excludes_path(Utf8Path::new("incubator/tools"), selected));
        // A glob matching below the selection still applies.
        assert!(set.excludes_path(Utf8Path::new("incubator/lab"), selected));
        assert!(set.excludes_path(Utf8Path::new("incubator/lab/api"), selected));
        // A member above the selection (the owner) is never excluded, whatever matches it.
        assert!(!set.excludes_path(
            Utf8Path::new("incubator"),
            Some(Utf8Path::new("incubator/lab"))
        ));
        assert!(!set.excludes_path(Utf8Path::new(""), selected));
    }

    #[test]
    fn package_exclude_set_matches_member_by_name_glob() {
        let set = PackageExcludeSet::compile(&["@globex/*".to_string()]).expect("compile");
        // Excluded by scoped package-name glob regardless of where it lives.
        assert!(set.excludes_name("@globex/website"));
        assert!(set.excludes_name("@globex/api"));
        // A different scope / unscoped name is kept.
        assert!(!set.excludes_name("@acme/admin"));
        assert!(!set.excludes_name("root-pkg"));
    }

    #[test]
    fn empty_exclude_sets_match_nothing() {
        assert!(
            !FolderExcludeSet::compile(&[])
                .expect("compile")
                .excludes_path(Utf8Path::new("apps/admin"), None)
        );
        assert!(
            !PackageExcludeSet::compile(&[])
                .expect("compile")
                .excludes_name("@globex/api")
        );
    }

    fn touch(path: &Utf8Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(path, "").expect("write");
    }

    #[test]
    fn topmost_only_skips_nested_markers() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = utf8(tmp.path());
        touch(&root.join("Cargo.lock"));
        touch(&root.join("vendored/grammar/Cargo.lock"));

        let found = find_marker_dirs(&root, "Cargo.lock", false, &[], true).expect("scan");
        assert_eq!(found, vec![root]);
    }

    #[test]
    fn project_scan_carries_nested_marked_dirs_for_appeal() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::create_dir_all(root.join("incubator"))?;
        std::fs::write(root.join("Cargo.toml"), "")?;
        std::fs::write(root.join("incubator/Cargo.toml"), "")?;

        let found = find_project_marker_dirs(&root, cargo_marker(), false, &[])?;

        assert_eq!(found.primary, vec![root.clone()]);
        assert_eq!(found.nested, vec![root.join("incubator")]);
        Ok(())
    }

    /// A tree a package manager fetches or builds into is pruned whether or not anything ignores
    /// it, while an authored directory of the same name, lacking the tool's evidence, is scanned.
    #[test]
    fn managed_trees_are_pruned_without_gitignore() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        for file in [
            "mix.exs",
            "deps/nimble_options/mix.lock",
            "_build/dev/lib/x/mix.lock",
            "node_modules/left-pad/mix.lock",
            "Cargo.toml",
            "target/package/demo/mix.lock",
            "target/service/mix.lock",
            "java/pom.xml",
            "java/target/dependency/x/mix.lock",
            "vendor/modules.txt",
            "vendor/github.com/x/mix.lock",
            "ruby/Gemfile",
            "ruby/vendor/bundle/gems/rake/mix.lock",
            "ruby/vendor/cache/rack/mix.lock",
            "ruby/vendor/tools/mix.lock",
            "elixir/deps/mix.lock",
        ] {
            touch(&root.join(file));
        }
        let mix = ProjectMarker {
            marker: "mix.lock",
            manifest: "mix.exs",
            alternate_manifests: &[],
            workspace_root: false,
        };

        let found = find_project_marker_dirs_batch(
            &root,
            &[mix],
            WalkPolicy {
                respect_gitignore: false,
                exclude: &[],
                include_hidden: &[],
                selected: None,
            },
        )?;

        assert_eq!(
            found[0].primary,
            vec![
                root.join("elixir/deps"),
                root.join("ruby/vendor/tools"),
                root.join("target/service"),
            ]
        );
        Ok(())
    }

    #[test]
    fn project_scan_batches_distinct_adapter_markers() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::create_dir_all(root.join("rust"))?;
        std::fs::create_dir_all(root.join("go/service"))?;
        std::fs::write(root.join("rust/Cargo.toml"), "")?;
        std::fs::write(root.join("go/go.mod"), "")?;
        std::fs::write(root.join("go/service/go.mod"), "")?;
        let markers = [
            cargo_marker(),
            ProjectMarker {
                marker: "go.mod",
                manifest: "go.mod",
                alternate_manifests: &[],
                workspace_root: false,
            },
        ];

        let found = find_project_marker_dirs_batch(
            &root,
            &markers,
            WalkPolicy {
                respect_gitignore: false,
                exclude: &[],
                include_hidden: &[],
                selected: None,
            },
        )?;

        assert_eq!(found[0].primary, vec![root.join("rust")]);
        assert_eq!(found[0].nested, [] as [Utf8PathBuf; 0]);
        assert_eq!(
            found[1].primary,
            vec![root.join("go"), root.join("go/service")]
        );
        assert_eq!(found[1].nested, [] as [Utf8PathBuf; 0]);
        Ok(())
    }

    #[test]
    fn without_topmost_all_markers_are_reported() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = utf8(tmp.path());
        touch(&root.join("go.mod"));
        touch(&root.join("svc/api/go.mod"));

        let found = find_marker_dirs(&root, "go.mod", false, &[], false).expect("scan");
        assert_eq!(found, vec![root.clone(), root.join("svc/api")]);
    }

    #[test]
    fn exclude_by_bare_name_prunes_at_any_depth() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = utf8(tmp.path());
        touch(&root.join("uv.lock"));
        touch(&root.join("third_party/dep/uv.lock"));

        let excludes = vec!["third_party".to_string()];
        let found = find_marker_dirs(&root, "uv.lock", false, &excludes, false).expect("scan");
        assert_eq!(found, vec![root]);
    }

    fn cargo_marker() -> ProjectMarker {
        ProjectMarker {
            marker: "Cargo.toml",
            manifest: "Cargo.toml",
            alternate_manifests: &[],
            workspace_root: true,
        }
    }

    fn policy<'a>(exclude: &'a [String], selected: Option<&'a Utf8Path>) -> WalkPolicy<'a> {
        WalkPolicy {
            respect_gitignore: false,
            exclude,
            include_hidden: &[],
            selected,
        }
    }

    /// The scenario behind `cooldown -C incubator …`: the repo root excludes `incubator`, so the
    /// default scan never enters it.
    /// Naming it lifts the prune for that path (and the ancestors leading to it) — the nested
    /// marked directory is found and carried for the adapter's nested-workspace appeal — while the
    /// same glob still prunes everywhere else, including below the selection.
    #[test]
    fn explicitly_selected_directory_is_not_pruned_by_exclude_folders() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = utf8(tmp.path());
        touch(&root.join("Cargo.toml"));
        touch(&root.join("labs/incubator/Cargo.toml"));
        touch(&root.join("labs/incubator/vendor/incubator/Cargo.toml"));
        touch(&root.join("other/incubator/Cargo.toml"));
        let excludes = vec!["incubator".to_string()];

        let pruned =
            find_project_marker_dirs_batch(&root, &[cargo_marker()], policy(&excludes, None))?
                .remove(0);
        assert_eq!(pruned.primary, vec![root.clone()]);
        assert!(
            pruned.nested.is_empty(),
            "the default scan prunes every `incubator`"
        );

        let selected = root.join("labs/incubator");
        let found = find_project_marker_dirs_batch(
            &root,
            &[cargo_marker()],
            policy(&excludes, Some(&selected)),
        )?
        .remove(0);
        assert_eq!(found.primary, vec![root.clone()]);
        assert_eq!(
            found.nested,
            vec![selected],
            "only the selected `incubator` is entered; the sibling and the nested one stay pruned"
        );
        Ok(())
    }

    fn uv_marker() -> ProjectMarker {
        ProjectMarker {
            marker: "uv.lock",
            manifest: "pyproject.toml",
            alternate_manifests: &[],
            workspace_root: false,
        }
    }

    /// Lifting an excluded ancestor opens only the path to the selection and the selection's own
    /// subtree: the ancestor's other children stay pruned, so a broken sibling can never fail a
    /// run that never asked for it.
    /// A selection outside the root lifts nothing.
    #[test]
    fn a_lifted_ancestor_admits_only_the_selected_path() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = utf8(tmp.path());
        touch(&root.join("apps/web/uv.lock"));
        touch(&root.join("apps/web/tools/uv.lock"));
        touch(&root.join("apps/api/uv.lock"));
        let excludes = vec!["apps".to_string()];

        let scan = |selected: Option<&Utf8Path>| -> eyre::Result<Vec<Utf8PathBuf>> {
            Ok(
                find_project_marker_dirs_batch(&root, &[uv_marker()], policy(&excludes, selected))?
                    .remove(0)
                    .primary,
            )
        };

        assert_eq!(scan(None)?, [] as [Utf8PathBuf; 0]);
        assert_eq!(
            scan(Some(&root.join("apps/web")))?,
            vec![root.join("apps/web"), root.join("apps/web/tools")],
            "the selection and what lies below it are found; the sibling `apps/api` is not"
        );
        assert_eq!(
            scan(Some(Utf8Path::new("/elsewhere")))?,
            [] as [Utf8PathBuf; 0]
        );
        Ok(())
    }

    /// A dot-directory is never scanned by default, but naming one (or a path through one) enters
    /// it like any other selection.
    #[test]
    fn a_hidden_selection_is_entered() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = utf8(tmp.path());
        touch(&root.join("uv.lock"));
        touch(&root.join(".scratch/proj/uv.lock"));
        touch(&root.join(".other/uv.lock"));

        let found =
            find_project_marker_dirs_batch(&root, &[uv_marker()], policy(&[], None))?.remove(0);
        assert_eq!(found.primary, vec![root.clone()]);

        let selected = root.join(".scratch/proj");
        let found =
            find_project_marker_dirs_batch(&root, &[uv_marker()], policy(&[], Some(&selected)))?
                .remove(0);
        assert_eq!(found.primary, vec![root.clone(), selected]);
        Ok(())
    }

    /// The layout `include-hidden` exists for: real projects under `.agents` and `.github`, a
    /// virtualenv inside one of them, and a dot-directory nobody opted into.
    fn hidden_layout() -> eyre::Result<(tempfile::TempDir, Utf8PathBuf)> {
        let tmp = tempfile::tempdir()?;
        let root = utf8(tmp.path());
        for marker in [
            "uv.lock",
            ".agents/hooks/uv.lock",
            ".agents/skills/comments/uv.lock",
            ".agents/hooks/.venv/lib/uv.lock",
            ".github/scripts/uv.lock",
            ".other/uv.lock",
            ".git/modules/uv.lock",
        ] {
            touch(&root.join(marker));
        }
        Ok((tmp, root))
    }

    fn scan_hidden(
        root: &Utf8Path,
        exclude: &[&str],
        include_hidden: &[&str],
    ) -> eyre::Result<Vec<String>> {
        let exclude = exclude.iter().map(ToString::to_string).collect::<Vec<_>>();
        let include_hidden = include_hidden
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let found = find_project_marker_dirs_batch(
            root,
            &[uv_marker()],
            WalkPolicy {
                respect_gitignore: false,
                exclude: &exclude,
                include_hidden: &include_hidden,
                selected: None,
            },
        )?
        .remove(0);
        Ok(found
            .primary
            .iter()
            .map(|dir| {
                dir.strip_prefix(root)
                    .map(|rel| {
                        rel.components()
                            .map(|c| c.as_str())
                            .collect::<Vec<_>>()
                            .join("/")
                    })
                    .unwrap_or_else(|_| dir.to_string())
            })
            .collect())
    }

    /// Without `include-hidden` no dot-directory is walked; with it, the named ones are walked
    /// like ordinary directories while a dot-directory nested inside them stays pruned.
    #[test]
    fn include_hidden_walks_only_the_named_dot_directories() -> eyre::Result<()> {
        let (_tmp, root) = hidden_layout()?;

        assert_eq!(scan_hidden(&root, &[], &[])?, [""]);
        assert_eq!(
            scan_hidden(&root, &[], &[".agents", ".github"])?,
            [
                "",
                ".agents/hooks",
                ".agents/skills/comments",
                ".github/scripts"
            ],
            "the included trees are walked; `.agents/hooks/.venv` and `.other` are not"
        );
        // A trailing slash or a leading anchor matches the same way `exclude-folders` does.
        assert_eq!(
            scan_hidden(&root, &[], &["/.github/"])?,
            ["", ".github/scripts"]
        );
        // A nested dot-directory is walked only once a glob matches it as well.
        assert_eq!(
            scan_hidden(&root, &[], &[".agents", ".venv"])?,
            [
                "",
                ".agents/hooks",
                ".agents/hooks/.venv/lib",
                ".agents/skills/comments"
            ]
        );
        Ok(())
    }

    /// `.git` is never walked, however broad the glob.
    #[test]
    fn include_hidden_never_walks_git() -> eyre::Result<()> {
        let (_tmp, root) = hidden_layout()?;
        for glob in [".*", ".git", "**"] {
            let found = scan_hidden(&root, &[], &[glob])?;
            assert!(
                !found.iter().any(|dir| dir.starts_with(".git/")),
                "`{glob}` must not reach `.git`: {found:?}"
            );
        }
        assert!(scan_hidden(&root, &[], &[".*"])?.contains(&".other".to_string()));
        Ok(())
    }

    /// `exclude-folders` outranks `include-hidden`, both on the included directory itself and
    /// below it.
    #[test]
    fn exclude_folders_beat_include_hidden() -> eyre::Result<()> {
        let (_tmp, root) = hidden_layout()?;
        assert_eq!(
            scan_hidden(&root, &[".agents/hooks"], &[".agents", ".github"])?,
            ["", ".agents/skills/comments", ".github/scripts"]
        );
        assert_eq!(
            scan_hidden(&root, &[".agents"], &[".agents", ".github"])?,
            ["", ".github/scripts"]
        );
        Ok(())
    }

    /// An included dot-directory still honors `.gitignore`.
    #[test]
    fn include_hidden_keeps_gitignore() -> eyre::Result<()> {
        let (_tmp, root) = hidden_layout()?;
        std::fs::write(root.join(".gitignore"), ".agents/skills/\n")?;
        let include_hidden = vec![".agents".to_string()];
        let found = find_project_marker_dirs_batch(
            &root,
            &[uv_marker()],
            WalkPolicy {
                respect_gitignore: true,
                exclude: &[],
                include_hidden: &include_hidden,
                selected: None,
            },
        )?
        .remove(0);
        assert_eq!(
            found.primary,
            vec![root.clone(), root.join(".agents/hooks")]
        );
        Ok(())
    }

    /// Gitignore rules are not lifted, but a selection they hide is an error naming the escape
    /// hatch rather than an empty scan the run would report as clean.
    #[test]
    fn a_gitignored_selection_is_an_error() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = utf8(tmp.path());
        std::fs::create_dir(root.join(".git"))?;
        std::fs::write(root.join(".gitignore"), "vendor/\n")?;
        touch(&root.join("uv.lock"));
        touch(&root.join("vendor/proj/uv.lock"));
        let selected = root.join("vendor/proj");

        let error = find_project_marker_dirs_batch(
            &root,
            &[uv_marker()],
            WalkPolicy {
                respect_gitignore: true,
                exclude: &[],
                include_hidden: &[],
                selected: Some(&selected),
            },
        )
        .expect_err("a gitignored selection must not scan to nothing");
        assert!(
            error.to_string().contains("--no-gitignore"),
            "the error names the escape hatch: {error}"
        );

        let found = find_project_marker_dirs_batch(
            &root,
            &[uv_marker()],
            WalkPolicy {
                respect_gitignore: false,
                exclude: &[],
                include_hidden: &[],
                selected: Some(&selected),
            },
        )?
        .remove(0);
        assert_eq!(found.primary, vec![root.clone(), selected]);
        Ok(())
    }

    #[test]
    fn exclude_with_trailing_slash_matches_like_bare_name() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = utf8(tmp.path());
        touch(&root.join("uv.lock"));
        touch(&root.join("examples/dep/uv.lock"));
        touch(&root.join("nested/examples/uv.lock"));

        // `"examples/"` is the natural directory-exclude idiom; the trailing slash must not change
        // its meaning.
        // Like the bare name, it prunes `examples/` at any depth.
        let excludes = vec!["examples/".to_string()];
        let found = find_marker_dirs(&root, "uv.lock", false, &excludes, false).expect("scan");
        assert_eq!(found, vec![root]);
    }

    #[test]
    fn exclude_with_leading_slash_anchors_to_root() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = utf8(tmp.path());
        touch(&root.join("uv.lock"));
        touch(&root.join("examples/uv.lock"));
        touch(&root.join("nested/examples/uv.lock"));

        // `/examples` anchors to the repo root: the top-level examples is pruned, the nested one is
        // kept (unlike the bare name, which would prune both).
        let excludes = vec!["/examples".to_string()];
        let found = find_marker_dirs(&root, "uv.lock", false, &excludes, false).expect("scan");
        assert_eq!(found, vec![root.clone(), root.join("nested/examples")]);
    }

    #[test]
    fn marker_in_a_gitignored_directory_is_pruned() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = utf8(tmp.path());
        // A real git repo is required for .gitignore to take effect.
        std::fs::create_dir_all(root.join(".git")).expect("git dir");
        touch(&root.join("Cargo.lock"));
        // A generated/cache directory carrying a stray lockfile (e.g. a vendored grammar fixture).
        std::fs::write(root.join(".gitignore"), "_cache/\n").expect("gitignore");
        touch(&root.join("_cache/grammar/Cargo.lock"));

        let respected = find_marker_dirs(&root, "Cargo.lock", true, &[], false).expect("scan");
        assert_eq!(
            respected,
            vec![root.clone()],
            "_cache/ is gitignored, so its lock is skipped"
        );

        let unrespected = find_marker_dirs(&root, "Cargo.lock", false, &[], false).expect("scan");
        assert_eq!(
            unrespected,
            vec![root.clone(), root.join("_cache/grammar")],
            "with --no-gitignore the stray nested lock is found"
        );
    }

    #[test]
    fn marker_ignored_at_file_level_is_still_detected() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = utf8(tmp.path());
        std::fs::create_dir_all(root.join(".git")).expect("git dir");
        touch(&root.join("Cargo.lock"));
        // Libraries routinely gitignore their own lockfile; a ripgrep `.ignore` may hide it from
        // search.
        // Neither should make the project disappear because the marker is tested per directory.
        std::fs::write(root.join(".gitignore"), "Cargo.lock\n").expect("gitignore");
        std::fs::write(root.join(".ignore"), "**/*.lock\n").expect("rgignore");

        let found = find_marker_dirs(&root, "Cargo.lock", true, &[], true).expect("scan");
        assert_eq!(
            found,
            vec![root],
            "a file-level-ignored lockfile is still a project"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_lock_symlink_does_not_mark_a_project() -> eyre::Result<()> {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir()?;
        let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf())
            .map_err(|path| eyre::eyre!("temporary path is not UTF-8: {}", path.display()))?;
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n")?;
        symlink("missing.lock", root.join("Cargo.lock"))?;

        let found = find_marker_dirs(&root, "Cargo.lock", false, &[], true)?;

        assert_eq!(found, [] as [Utf8PathBuf; 0]);
        Ok(())
    }

    #[test]
    fn invalid_exclude_glob_is_a_config_error() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = utf8(tmp.path());
        let err = find_marker_dirs(&root, "Cargo.lock", false, &["a/**/[".to_string()], false)
            .expect_err("bad glob");
        std::assert_matches!(err, CoreError::Config(_));
    }

    #[test]
    fn recovery_scan_finds_hidden_and_ignored_projects_but_prunes_bulk_trees() -> eyre::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = Utf8Path::from_path(tmp.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        std::fs::create_dir_all(root.join(".git"))?;
        std::fs::write(root.join(".gitignore"), "ignored/\n")?;
        for marker in [
            "ignored/project/.recovery.123.0.publish",
            ".hidden/project/recovery",
            "target/fixture/.recovery.123.0.publish",
        ] {
            let marker = root.join(marker);
            std::fs::create_dir_all(
                marker
                    .parent()
                    .ok_or_else(|| eyre::eyre!("recovery marker has no parent"))?,
            )?;
            std::fs::write(marker, "")?;
        }

        let found = find_recovery_artifact_dirs(root, |name| {
            matches!(name, "recovery" | ".recovery.123.0.publish")
        });
        assert_eq!(
            found.dirs,
            vec![root.join(".hidden/project"), root.join("ignored/project")]
        );
        assert_eq!(found.skipped_unreadable, [] as [String; 0]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn recovery_scan_skips_an_unreadable_subtree_instead_of_failing() -> eyre::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir()?;
        let root = Utf8Path::from_path(tmp.path())
            .ok_or_else(|| eyre::eyre!("temporary path is not UTF-8"))?;
        let project = root.join("project");
        // Not in the pruned-name list — e.g. a root-owned `data/` volume mount inside the repo.
        let sealed = root.join("data");
        std::fs::create_dir_all(&project)?;
        std::fs::create_dir_all(&sealed)?;
        std::fs::write(project.join("recovery"), "")?;
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000))?;

        let result = find_recovery_artifact_dirs(root, |name| name == "recovery");
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755))?;

        assert_eq!(
            result.dirs,
            vec![project],
            "the interrupted project the walk can see is still recovered"
        );
        // The skip is not fully fail-closed (a nested repository or orphan artifacts behind the
        // unreadable subtree escape silently), so it must surface as a warning, not a debug trace.
        let warning = result
            .skipped_unreadable
            .first()
            .ok_or_else(|| eyre::eyre!("the unreadable subtree must be reported"))?;
        assert!(
            warning.contains(sealed.as_str()),
            "the warning names the unreadable path, got: {warning}"
        );
        Ok(())
    }
}
