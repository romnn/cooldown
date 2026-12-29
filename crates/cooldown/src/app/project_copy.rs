//! Heuristic throwaway copies used for previews by adapters without tool-specific staging.
//!
//! `outdated` and `--dry-run` run real resolvers without touching source lockfiles or manifests.
//! Adapters that publish isolated mutations provide their own faithful staging strategy instead.

use cooldown_core::{CoreError, Project, ResolveInputs};
use std::collections::HashMap;

/// Directory names pruned from every selective copy walk, beside the directories that
/// [`is_generated`] recognizes: `target`, `venv`, `vendor` and `testdata` are ordinary package names in
/// Go, for example.
const SKIP_DIRS: &[&str] = &[
    ".venv",
    ".git",
    ".jj",
    ".hg",
    ".svn",
    "__pycache__",
    "node_modules",
];

/// A project copied into a throwaway temp directory.
///
/// The copy is deleted when this value drops, so resolver mutations never reach the source tree.
/// Hold it for as long as the copied [`Project`] is in use.
pub(crate) struct ProjectCopy {
    /// Kept so the temp directory lives as long as the copy; dropping it removes the tree.
    #[expect(dead_code, reason = "the field keeps the copied project tree alive")]
    scratch: tempfile::TempDir,
    /// The copied project, rooted inside the temp directory.
    pub(crate) project: Project,
    /// The place of each external root in the copy, under the name it was given by.
    staged: HashMap<camino::Utf8PathBuf, camino::Utf8PathBuf>,
    /// How real-tree paths map into the scratch tree, kept so a report can spell the copy's
    /// paths as the source's.
    rebase: StagedRebase,
    /// What the scratch root is spelled as in a report: the project root exactly as the run
    /// spells it when nothing is staged above it, since the canonical form the rebase needs can
    /// differ (`/var` vs `/private/var`) from the path the reader passed and every other row
    /// shows; the staging ancestor otherwise.
    source_spelling: camino::Utf8PathBuf,
}

impl ProjectCopy {
    /// Copy only the files the resolver reads (`inputs`) from `project`'s tree into a fresh temp
    /// directory and return a [`Project`] with a canonical root and its manifest rebased onto the
    /// copy.
    ///
    /// This copies only the manifests, lockfiles, configuration, and source extensions declared by
    /// `inputs`.
    /// A blind recursive copy could duplicate gigabytes of unrelated monorepo data into a tempdir.
    /// The source tree is read but never written, and the heuristic copy is discarded on drop.
    ///
    /// `external_roots` are the local dependency sources the resolver must read beyond what the
    /// selective copy keeps ([`cooldown_core::ToolWrite::external_resolve_roots`]): the copy then
    /// reproduces the shared topology — the project and each root staged at their positions
    /// relative to the deepest common ancestor — so a relative reference (`editable+../sibling`)
    /// resolves inside the copy instead of dangling at a path only the real tree has. A root may
    /// also live *inside* the project (an in-tree archive file whose extension matches no
    /// resolver input); it is staged at its project-relative position the same way. In-tree
    /// symlinks whose canonical targets land under the staged topology are recreated pointing at
    /// the staged location, so a lock reference through the link resolves too. That holds even
    /// with no external roots at all: the project root then anchors the mapping, so an in-tree
    /// link to an in-tree target survives the copy instead of being dropped.
    pub(crate) fn create(
        project: &Project,
        inputs: &ResolveInputs,
        external_roots: &[camino::Utf8PathBuf],
    ) -> cooldown_core::Result<Self> {
        let manifest_rel = project.manifest.strip_prefix(&project.root).map_err(|_| {
            CoreError::System(format!(
                "project manifest {} is outside project root {}",
                project.manifest, project.root
            ))
        })?;
        let scratch = tempfile::tempdir()?;
        let scratch_path = std::fs::canonicalize(scratch.path())?;
        let scratch_root = camino::Utf8PathBuf::from_path_buf(scratch_path).map_err(|path| {
            CoreError::PathEncoding(format!(
                "temp dir path is not valid UTF-8: {}",
                path.display()
            ))
        })?;

        // Ancestor computation compares every root with the project root, so both are spelled the
        // one way this canonicalization spells them: an adapter may hand a root through a link,
        // or on Windows without the verbatim `\\?\` prefix this adds, and a root spelled
        // otherwise would match no prefix and be silently left out of the copy.
        let canonical_root = canonical(&project.root);
        let mut links = Vec::new();
        // An in-tree file keeps its path through linked directories.
        let roots: Vec<_> = external_roots
            .iter()
            .map(|root| match (root.parent(), root.file_name()) {
                _ if let Some(rel) = in_tree_file(root, &project.root) => {
                    let path = canonical_root.join(rel);
                    let named = path.clone();
                    Followed { path, named }
                }
                // A resolver opens a file by the name it found, even for a symlink.
                (Some(directory), Some(name)) if root.is_file() => {
                    let directory = follow_links(directory, &project.root, &mut links);
                    Followed {
                        path: directory.path.join(name),
                        named: directory.named.join(name),
                    }
                }
                _ => follow_links(root, &project.root, &mut links),
            })
            .collect();
        // Without external roots — or when they share no prefix with the project — the project
        // root itself anchors the rebase: nothing extra is staged, but the walk still needs the
        // mapping to recreate an in-tree symlink whose canonical target is also in-tree at that
        // target's copy-relative position.
        let sources = roots.iter().map(|root| &root.path);
        let sources = sources.chain(links.iter().map(|link| &link.at));
        let ancestor =
            staging_ancestor(&canonical_root, sources).unwrap_or_else(|| canonical_root.clone());
        let source_spelling = if ancestor == canonical_root {
            project.root.clone()
        } else {
            ancestor.clone()
        };
        // The copy keeps the name of the directory it reproduces, which a tool can take for the
        // project's own, as Gradle names a root project after its directory.
        let scratch_root = match ancestor.file_name() {
            Some(name) => {
                let named = scratch_root.join(name);
                std::fs::create_dir(&named)?;
                named
            }
            None => scratch_root,
        };
        let rebase = StagedRebase {
            ancestor,
            scratch_root,
        };
        let mut staged = HashMap::new();
        for (given, Followed { path: root, named }) in external_roots.iter().zip(&roots) {
            let Some(dest) = rebase.rebase(root) else {
                continue;
            };
            if let Some(named) = rebase.rebase(named) {
                staged.insert(given.clone(), named);
            }
            // The project follows below.
            if *root == canonical_root {
                continue;
            }
            // A single-file root (a local wheel/sdist archive) is reproduced verbatim:
            // the selective tree copy would filter it out as neither manifest nor source,
            // yet the archive itself is exactly what the resolver reads.
            if root.is_file() {
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(root.as_std_path(), dest.as_std_path())?;
            } else {
                copy_project_tree(
                    root.as_std_path(),
                    dest.as_std_path(),
                    inputs,
                    Some(&rebase),
                )?;
            }
        }
        let project_dest = rebase
            .rebase(&canonical_root)
            .unwrap_or_else(|| rebase.scratch_root.clone());
        copy_project_tree(
            project.root.as_std_path(),
            project_dest.as_std_path(),
            inputs,
            Some(&rebase),
        )?;

        rebase.stage_links(&links)?;

        let copied_manifest = project_dest.join(manifest_rel);
        let copied = Project {
            root: project_dest,
            kind: project.kind,
            manifest: copied_manifest,
            exclude_newer: project.exclude_newer.clone(),
            exclude_newer_package: project.exclude_newer_package.clone(),
            generated_members: project.generated_members.clone(),
        };
        Ok(ProjectCopy {
            scratch,
            project: copied,
            staged,
            rebase,
            source_spelling,
        })
    }

    /// A preview copy of `project` for `writer`: its resolver inputs and the roots it names.
    ///
    /// # Errors
    ///
    /// Returns the error that keeps `writer` from naming its roots or from finishing the copy, or
    /// that stops the copy.
    pub(crate) async fn for_preview(
        project: &Project,
        writer: &dyn cooldown_core::ToolWrite,
    ) -> cooldown_core::Result<Self> {
        let roots = writer.external_resolve_roots(project).await?;
        let copy = Self::create(project, &writer.resolve_inputs(), &roots)?;
        writer
            .finish_preview(project, &copy.project, &copy.staged)
            .await?;
        Ok(copy)
    }

    /// The canonical root of everything copied: the project and what is staged beside it.
    pub(crate) fn tree(&self) -> &camino::Utf8Path {
        &self.rebase.scratch_root
    }

    /// The scratch tree and what to spell it as in a report: a path under the copy — the
    /// project's own or a staged sibling's (an out-of-tree path dependency) — is the source path
    /// at the same offset from the ancestor, spelled as the run spells the project root when
    /// nothing is staged above it.
    pub(crate) fn relabel_roots(&self) -> (&camino::Utf8Path, &camino::Utf8Path) {
        (&self.rebase.scratch_root, &self.source_spelling)
    }
}

/// Maps a canonical real-tree path under the staging ancestor to its position inside the scratch
/// copy. Shared by root staging and the tree walk so both stage — and link to — the same layout.
struct StagedRebase {
    ancestor: camino::Utf8PathBuf,
    scratch_root: camino::Utf8PathBuf,
}

impl StagedRebase {
    /// `None` when `path` is outside the ancestor: nothing of it is staged in the copy.
    fn rebase(&self, path: &camino::Utf8Path) -> Option<camino::Utf8PathBuf> {
        let rel = path.strip_prefix(&self.ancestor).ok()?;
        // `join("")` would append a trailing separator; the ancestor itself (a copy whose only
        // roots are in-tree) maps to the scratch root as-is.
        Some(if rel.as_str().is_empty() {
            self.scratch_root.clone()
        } else {
            self.scratch_root.join(rel)
        })
    }

    /// Creates those of the `links` that no walk has come across.
    fn stage_links(&self, links: &[Link]) -> std::io::Result<()> {
        for Link { at, target } in links {
            if let Some(at) = self.rebase(at).filter(|at| !at.is_symlink())
                && let Some(parent) = at.parent()
            {
                std::fs::create_dir_all(parent)?;
                self.link(target, at.as_std_path());
            }
        }
        Ok(())
    }

    /// Creates a link at `link` in the copy to the staged position of the canonical `target`, if it
    /// has one.
    ///
    /// Best-effort, like unreadable entries: a preview that cannot create the link (e.g. missing
    /// symlink privilege on Windows) degrades to the dangling-reference failure it would have hit
    /// anyway.
    fn link(&self, target: &camino::Utf8Path, link: &std::path::Path) {
        if let Some(staged) = self.rebase(target)
            && let Err(err) = create_symlink(staged.as_std_path(), target.as_std_path(), link)
        {
            tracing::debug!(path = %link.display(), error = %err, "skipping symlink while staging project copy");
        }
    }
}

fn canonical(path: &camino::Utf8Path) -> camino::Utf8PathBuf {
    std::fs::canonicalize(path.as_std_path())
        .ok()
        .and_then(|path| camino::Utf8PathBuf::from_path_buf(path).ok())
        .unwrap_or_else(|| path.to_owned())
}

/// A link to a directory on the way to a staged root, which the copy needs under the same name.
struct Link {
    /// The link itself, in its canonical directory.
    at: camino::Utf8PathBuf,
    /// The canonical path of the directory.
    target: camino::Utf8PathBuf,
}

/// A path whose links were followed.
struct Followed {
    /// The canonical path.
    path: camino::Utf8PathBuf,
    /// The path through those links, which the copy has too. A file can name others relative to the
    /// directory it was found in, whatever that links to.
    named: camino::Utf8PathBuf,
}

/// Follows the links on the way to `directory` and adds them to `links`.
///
/// Links that also lead to `project_root` are left out: the copy starts below them.
fn follow_links(
    directory: &camino::Utf8Path,
    project_root: &camino::Utf8Path,
    links: &mut Vec<Link>,
) -> Followed {
    let mut above = project_root.ancestors();
    let shared = above.find_map(|above| Some((above, directory.strip_prefix(above).ok()?)));
    let (mut path, below) = match shared {
        Some((shared, below)) => (canonical(shared), below),
        None => (canonical(directory), camino::Utf8Path::new("")),
    };
    let mut named = path.clone();
    for part in below.components() {
        let at = path.join(part);
        path = canonical(&at);
        named = match part {
            camino::Utf8Component::Normal(name) => named.join(name),
            _ => path.clone(),
        };
        if at.is_symlink() {
            let target = path.clone();
            links.push(Link { at, target });
        }
    }
    Followed { path, named }
}

/// The deepest common ancestor of the project root and every external dependency root — the
/// directory whose layout the copy must reproduce for relative references between them to
/// resolve. `None` when the paths share no prefix at all (a Windows-style second drive; the copy
/// then stays rooted at the project, which at worst reproduces the dangling-reference failure this
/// staging exists to avoid). The filesystem root is a legitimate ancestor: a
/// container layout (`/app` project, `/deps` editable) has no deeper one, and only the declared
/// roots are staged at their `/`-relative positions — never the whole filesystem — so the copy
/// stays bounded.
fn staging_ancestor<'path>(
    project_root: &camino::Utf8Path,
    staged: impl Iterator<Item = &'path camino::Utf8PathBuf>,
) -> Option<camino::Utf8PathBuf> {
    let mut ancestor = project_root.to_owned();
    for root in staged {
        while !root.starts_with(&ancestor) {
            if !ancestor.pop() {
                tracing::debug!(
                    project = %project_root,
                    "external dependency roots share no path prefix with the project; preview copy stays project-rooted"
                );
                return None;
            }
        }
    }
    Some(ancestor)
}

/// Recursively copies the inputs selected by a generic preview adapter into `dest`.
///
/// Only the directory structure needed to place selected files is recreated.
/// Virtual environments, VCS metadata, dependency stores, build output, and vendored trees are pruned.
/// Dot-prefixed directories are traversed only for explicit [`ResolveInputs::path_prefixes`].
/// With a `rebase` context, a symlink whose canonical target falls under the staging ancestor is
/// recreated pointing at the staged position of that target; other symlinks are skipped.
/// An unreadable entry is skipped because this copy supports best-effort previews, not publication.
fn copy_project_tree(
    src: &std::path::Path,
    dest: &std::path::Path,
    inputs: &ResolveInputs,
    rebase: Option<&StagedRebase>,
) -> std::io::Result<()> {
    copy_project_tree_inner(src, dest, std::path::Path::new(""), inputs, rebase)
}

fn copy_project_tree_inner(
    src: &std::path::Path,
    dest: &std::path::Path,
    rel: &std::path::Path,
    inputs: &ResolveInputs,
    rebase: Option<&StagedRebase>,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dest)?;
    let entries = match std::fs::read_dir(src) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            tracing::debug!(path = %src.display(), "skipping unreadable path while staging project copy");
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                tracing::debug!(path = %entry.path().display(), "skipping unreadable path while staging project copy");
                continue;
            }
            Err(err) => return Err(err),
        };
        let name = entry.file_name();
        let from = entry.path();
        let to = dest.join(&name);
        let child_rel = rel.join(&name);
        if file_type.is_dir() {
            if should_prune_dir(&from, &child_rel, inputs) {
                continue;
            }
            copy_project_tree_inner(&from, &to, &child_rel, inputs, rebase)?;
        } else if file_type.is_file() {
            // Copy ONLY resolver inputs — never the full source/data tree.
            if !is_resolver_input(&child_rel, &name, inputs) {
                continue;
            }
            match std::fs::copy(&from, &to) {
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                    tracing::debug!(path = %from.display(), "skipping unreadable path while staging project copy");
                }
                Err(err) => {
                    return Err(std::io::Error::new(
                        err.kind(),
                        format!("{}: {err}", from.display()),
                    ));
                }
            }
        } else if file_type.is_symlink() {
            // The staged topology can be reached through an in-tree symlink (`libs/shared`
            // linking to an out-of-tree editable). The lock records the in-tree relative path, so
            // the copy must reproduce the link itself — the staged canonical bytes alone leave
            // that reference dangling. The link is recreated (rather than its target
            // materialized) so a resolver that canonicalizes still sees one identity for a target
            // that is also referenced directly. A link whose target falls outside the staged
            // topology — or any link when nothing is staged — stays skipped as before.
            if let Some(rebase) = rebase
                && let Ok(target) = std::fs::canonicalize(&from)
                && let Ok(target) = camino::Utf8PathBuf::from_path_buf(target)
            {
                rebase.link(&target, &to);
            }
        }
        // Other special entries (sockets, FIFOs) are irrelevant to resolution and are skipped.
    }
    Ok(())
}

/// The path of `root` relative to `project_root` when `root` is a file below it, spelled in
/// plain components only: `root/../x` leaves the project, so it is not one.
fn in_tree_file(
    root: &camino::Utf8Path,
    project_root: &camino::Utf8Path,
) -> Option<camino::Utf8PathBuf> {
    let rel = root.strip_prefix(project_root).ok()?;
    let plain = rel
        .components()
        .all(|part| matches!(part, camino::Utf8Component::Normal(_)));
    (plain && root.is_file()).then(|| rel.to_owned())
}

#[cfg(unix)]
fn create_symlink(
    staged: &std::path::Path,
    _canonical_target: &std::path::Path,
    link: &std::path::Path,
) -> std::io::Result<()> {
    std::os::unix::fs::symlink(staged, link)
}

/// Windows distinguishes file and directory links; pick by the canonical target's kind. The
/// staged copy may not exist yet when the walk meets the link (an in-tree target the walk has not
/// reached), while the canonical real path always does — and both are the same kind.
#[cfg(windows)]
fn create_symlink(
    staged: &std::path::Path,
    canonical_target: &std::path::Path,
    link: &std::path::Path,
) -> std::io::Result<()> {
    if canonical_target.is_dir() {
        std::os::windows::fs::symlink_dir(staged, link)
    } else {
        std::os::windows::fs::symlink_file(staged, link)
    }
}

fn should_prune_dir(dir: &std::path::Path, rel: &std::path::Path, inputs: &ResolveInputs) -> bool {
    let Some(name) = rel.file_name().and_then(std::ffi::OsStr::to_str) else {
        return true;
    };
    if SKIP_DIRS.contains(&name) || is_generated(dir) {
        return true;
    }
    if rel_is_under_dot_dir(rel) {
        return !path_prefix_relevant(rel, inputs);
    }
    false
}

/// Whether a tool made `dir`: a build directory, such as Cargo's `target`, a Python virtual
/// environment, or a tree of vendored dependencies.
fn is_generated(dir: &std::path::Path) -> bool {
    dir.join("CACHEDIR.TAG").is_file()
        || dir.join("pyvenv.cfg").is_file()
        || camino::Utf8Path::from_path(dir).is_some_and(crate::scan::is_vendored)
}

/// Whether a file is one the resolver reads: an exact manifest/lock/config basename, or a source file
/// whose extension a resolver validates against (`rs`, `go`). Everything else is skipped.
fn is_resolver_input(
    rel: &std::path::Path,
    name: &std::ffi::OsStr,
    inputs: &ResolveInputs,
) -> bool {
    if path_prefix_matches(rel, inputs) {
        return true;
    }
    let Some(name) = name.to_str() else {
        return false;
    };
    if inputs.filenames.contains(&name) {
        return true;
    }
    if let Some((_, extension)) = name.rsplit_once('.') {
        return inputs.source_extensions.contains(&extension);
    }
    false
}

fn rel_is_under_dot_dir(rel: &std::path::Path) -> bool {
    rel.components()
        .next()
        .and_then(|component| component.as_os_str().to_str())
        .is_some_and(|name| name.starts_with('.'))
}

fn path_prefix_relevant(rel: &std::path::Path, inputs: &ResolveInputs) -> bool {
    let Some(rel) = rel_slash(rel) else {
        return false;
    };
    inputs.path_prefixes.iter().any(|prefix| {
        rel == *prefix
            || rel
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
            || prefix
                .strip_prefix(rel.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn path_prefix_matches(rel: &std::path::Path, inputs: &ResolveInputs) -> bool {
    let Some(rel) = rel_slash(rel) else {
        return false;
    };
    inputs.path_prefixes.iter().any(|prefix| {
        rel == *prefix
            || rel
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn rel_slash(rel: &std::path::Path) -> Option<String> {
    Some(
        rel.to_str()?
            .trim_start_matches(std::path::MAIN_SEPARATOR)
            .replace(std::path::MAIN_SEPARATOR, "/"),
    )
}

#[cfg(test)]
mod tests {
    use super::{ProjectCopy, copy_project_tree, staging_ancestor};
    use cooldown_core::{Project, ResolveInputs, ToolId};

    #[test]
    fn copied_project_uses_a_canonical_root() {
        let src = tempfile::tempdir().expect("src");
        std::fs::write(src.path().join("package.json"), "{}").expect("write manifest");
        let root = camino::Utf8PathBuf::from_path_buf(src.path().to_path_buf())
            .expect("UTF-8 source path");
        let project = Project {
            root: root.clone(),
            kind: ToolId("test"),
            manifest: root.join("package.json"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let copy =
            ProjectCopy::create(&project, &ResolveInputs::DEFAULT, &[]).expect("copy project");
        let canonical_root = std::fs::canonicalize(copy.project.root.as_std_path())
            .expect("canonicalize copied root");

        assert_eq!(copy.project.root.as_std_path(), canonical_root.as_path());
        assert_eq!(
            copy.project.manifest,
            copy.project.root.join("package.json")
        );
        assert!(copy.project.manifest.exists());
    }

    #[test]
    fn copy_stages_external_dependency_roots_at_their_relative_positions() {
        // A uv project whose editable dependencies live in sibling directories: the copy must
        // reproduce the shared topology so `editable+../../packages/python/lib` resolves inside
        // the temp tree instead of dangling at a path only the real tree has.
        let repo = tempfile::tempdir().expect("repo");
        let base = repo.path();
        std::fs::create_dir_all(base.join("services/app")).expect("mkdir");
        std::fs::create_dir_all(base.join("packages/python/lib")).expect("mkdir");
        std::fs::write(base.join("services/app/pyproject.toml"), "[project]").expect("write");
        std::fs::write(base.join("services/app/uv.lock"), "version = 1").expect("write");
        std::fs::write(base.join("packages/python/lib/pyproject.toml"), "[project]")
            .expect("write");
        let canonical = |path: std::path::PathBuf| {
            camino::Utf8PathBuf::from_path_buf(
                std::fs::canonicalize(path).expect("canonicalize fixture path"),
            )
            .expect("UTF-8 fixture path")
        };
        let root = canonical(base.join("services/app"));
        let external = canonical(base.join("packages/python/lib"));
        let project = Project {
            root: root.clone(),
            kind: ToolId("test"),
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let copy = ProjectCopy::create(&project, &ResolveInputs::DEFAULT, &[external])
            .expect("copy project");

        assert!(
            copy.project.root.ends_with("services/app"),
            "the project sits at its ancestor-relative position: {}",
            copy.project.root
        );
        assert!(copy.project.manifest.exists());
        let staged_external = copy
            .project
            .root
            .parent()
            .and_then(camino::Utf8Path::parent)
            .expect("copy has ancestor levels")
            .join("packages/python/lib/pyproject.toml");
        assert!(
            staged_external.exists(),
            "the external root's manifest is staged at its relative position: {staged_external}"
        );
    }

    /// A `path` source references an archive file, not a directory: the copy reproduces the file
    /// verbatim at its relative position — the selective tree copy would filter it out as neither
    /// manifest nor source, yet the archive is exactly what the resolver reads.
    #[test]
    fn copy_stages_a_single_file_external_root_verbatim() {
        let repo = tempfile::tempdir().expect("repo");
        let base = repo.path();
        std::fs::create_dir_all(base.join("services/app")).expect("mkdir");
        std::fs::create_dir_all(base.join("vendor")).expect("mkdir");
        std::fs::write(base.join("services/app/pyproject.toml"), "[project]").expect("write");
        std::fs::write(base.join("vendor/pkg-1.0.tar.gz"), "archive-bytes").expect("write");
        let canonical = |path: std::path::PathBuf| {
            camino::Utf8PathBuf::from_path_buf(
                std::fs::canonicalize(path).expect("canonicalize fixture path"),
            )
            .expect("UTF-8 fixture path")
        };
        let root = canonical(base.join("services/app"));
        let archive = canonical(base.join("vendor/pkg-1.0.tar.gz"));
        let project = Project {
            root: root.clone(),
            kind: ToolId("test"),
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let copy = ProjectCopy::create(&project, &ResolveInputs::DEFAULT, &[archive])
            .expect("copy project");

        let staged = copy
            .project
            .root
            .parent()
            .and_then(camino::Utf8Path::parent)
            .expect("copy has ancestor levels")
            .join("vendor/pkg-1.0.tar.gz");
        assert_eq!(
            std::fs::read_to_string(&staged).expect("staged archive"),
            "archive-bytes",
            "the archive's bytes are staged at its relative position"
        );
    }

    /// An *in-tree* `path` archive (`vendor/pkg-1.0.tar.gz` under the project root) is staged at
    /// its project-relative position: the selective tree copy drops it, since its extension matches
    /// no resolver input, yet the archive is exactly what the copy's resolve reads.
    #[test]
    fn copy_stages_an_in_tree_archive_root_at_its_project_relative_position() {
        let repo = tempfile::tempdir().expect("repo");
        let base = repo.path();
        std::fs::create_dir_all(base.join("app/vendor")).expect("mkdir");
        std::fs::write(base.join("app/pyproject.toml"), "[project]").expect("write");
        std::fs::write(base.join("app/vendor/pkg-1.0.tar.gz"), "archive-bytes").expect("write");
        let canonical = |path: std::path::PathBuf| {
            camino::Utf8PathBuf::from_path_buf(
                std::fs::canonicalize(path).expect("canonicalize fixture path"),
            )
            .expect("UTF-8 fixture path")
        };
        let root = canonical(base.join("app"));
        let archive = canonical(base.join("app/vendor/pkg-1.0.tar.gz"));
        let project = Project {
            root: root.clone(),
            kind: ToolId("test"),
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let copy = ProjectCopy::create(&project, &ResolveInputs::DEFAULT, &[archive])
            .expect("copy project");

        // An all-in-tree root set makes the project root itself the staging ancestor; the copy
        // must still sit cleanly at the scratch root (no trailing-separator artifact).
        let canonical_copy_root = std::fs::canonicalize(copy.project.root.as_std_path())
            .expect("canonicalize copied root");
        assert_eq!(copy.project.root.as_std_path(), canonical_copy_root);
        assert!(copy.project.manifest.exists());
        assert_eq!(
            std::fs::read_to_string(copy.project.root.join("vendor/pkg-1.0.tar.gz"))
                .expect("staged archive"),
            "archive-bytes",
            "the in-tree archive's bytes are staged at its project-relative position"
        );
    }

    /// An in-tree root is staged however the adapter spells it: through a link, or on Windows
    /// without the verbatim prefix canonicalization adds, as the Yarn Berry adapter names the
    /// files of a `file:` folder.
    #[test]
    fn copy_stages_a_root_whatever_its_spelling() {
        let repo = tempfile::tempdir().expect("repo");
        let base = repo.path();
        std::fs::create_dir_all(base.join("app/local")).expect("mkdir");
        std::fs::write(base.join("app/package.json"), "{}").expect("write");
        std::fs::write(base.join("app/local/index.js"), "module.exports = 1;").expect("write");
        let canonical = std::fs::canonicalize(base.join("app")).expect("canonicalize fixture path");
        let root =
            camino::Utf8PathBuf::from_path_buf(canonical.clone()).expect("UTF-8 fixture path");
        let spelled = other_spelling(base, &canonical).join("local/index.js");
        let project = Project {
            root: root.clone(),
            kind: ToolId("test"),
            manifest: root.join("package.json"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let copy = ProjectCopy::create(
            &project,
            &ResolveInputs::DEFAULT,
            std::slice::from_ref(&spelled),
        )
        .expect("copy project");

        assert_ne!(spelled, root.join("local/index.js"));
        assert_eq!(
            std::fs::read_to_string(copy.project.root.join("local/index.js")).expect("staged root"),
            "module.exports = 1;"
        );
    }

    /// `canonical`, the canonical form of `base/app`, spelled another way that leads to it: through
    /// a link on Unix, without the verbatim prefix on Windows.
    #[cfg(unix)]
    fn other_spelling(base: &std::path::Path, canonical: &std::path::Path) -> camino::Utf8PathBuf {
        let link = base.join("link");
        std::os::unix::fs::symlink(canonical, &link).expect("link the project");
        camino::Utf8PathBuf::from_path_buf(link).expect("UTF-8 link path")
    }

    #[cfg(windows)]
    fn other_spelling(_base: &std::path::Path, canonical: &std::path::Path) -> camino::Utf8PathBuf {
        let canonical = canonical.to_str().expect("UTF-8 fixture path");
        let plain = canonical
            .strip_prefix(r"\\?\")
            .expect("canonicalization adds the verbatim prefix");
        camino::Utf8PathBuf::from(plain)
    }

    /// A root that is named through links beside the project is in the copy under that name too,
    /// wherever the links lead, and its place is in the copy also if the name leaves the project with
    /// `..`.
    #[cfg(unix)]
    #[test]
    fn copy_has_a_root_under_the_link_that_names_it() {
        let repo = tempfile::tempdir().expect("repo");
        let base = camino::Utf8Path::from_path(repo.path()).expect("UTF-8 fixture path");
        for directory in ["app/own", "real/lib"] {
            std::fs::create_dir_all(base.join(directory)).expect("mkdir");
            std::fs::write(base.join(directory).join("go.mod"), directory).expect("write");
        }
        std::fs::write(base.join("app/go.mod"), "app").expect("write");
        for (target, link) in [("real", "linked"), ("app/own", "own")] {
            std::os::unix::fs::symlink(target, base.join(link)).expect("link");
        }
        let project = Project {
            root: base.join("app"),
            kind: ToolId("test"),
            manifest: base.join("app/go.mod"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let around = base
            .join("app/../../")
            .join(base.file_name().expect("a name"));
        let roots = [
            base.join("linked/lib"),
            base.join("own"),
            around.join("real/lib"),
        ];
        let copy =
            ProjectCopy::create(&project, &ResolveInputs::DEFAULT, &roots).expect("copy project");

        for (named, contents) in [("linked/lib", "real/lib"), ("own", "app/own")] {
            let manifest = copy.project.root.join("..").join(named).join("go.mod");
            let copied = std::fs::read_to_string(&manifest).expect("a manifest in the copy");
            assert_eq!(copied, contents);
            let canonical = std::fs::canonicalize(&manifest).expect("canonicalize");
            assert!(canonical.starts_with(copy.tree()), "{canonical:?}");
        }
        for (root, named) in roots.iter().zip(["linked/lib", "own", "real/lib"]) {
            assert_eq!(copy.staged[root], copy.tree().join(named));
        }
    }

    /// An in-tree symlink whose target lives outside the project (`libs/shared` linking to a
    /// sibling checkout) resolves inside the copy: the canonical target is staged at its
    /// ancestor-relative position and the link itself is recreated pointing at that staged
    /// location, so the lock's in-tree relative reference does not dangle.
    #[cfg(unix)]
    #[test]
    fn copy_recreates_an_in_tree_symlink_to_a_staged_external_root() {
        let repo = tempfile::tempdir().expect("repo");
        let base = repo.path();
        std::fs::create_dir_all(base.join("services/app/libs")).expect("mkdir");
        std::fs::create_dir_all(base.join("shared/lib")).expect("mkdir");
        std::fs::write(base.join("services/app/pyproject.toml"), "[project]").expect("write");
        std::fs::write(base.join("shared/lib/pyproject.toml"), "[project]").expect("write");
        std::os::unix::fs::symlink(
            base.join("shared/lib"),
            base.join("services/app/libs/shared"),
        )
        .expect("symlink");
        let canonical = |path: std::path::PathBuf| {
            camino::Utf8PathBuf::from_path_buf(
                std::fs::canonicalize(path).expect("canonicalize fixture path"),
            )
            .expect("UTF-8 fixture path")
        };
        let root = canonical(base.join("services/app"));
        let external = canonical(base.join("shared/lib"));
        let project = Project {
            root: root.clone(),
            kind: ToolId("test"),
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let copy = ProjectCopy::create(&project, &ResolveInputs::DEFAULT, &[external])
            .expect("copy project");

        let link = copy.project.root.join("libs/shared");
        assert!(
            std::fs::symlink_metadata(link.as_std_path())
                .expect("link staged")
                .file_type()
                .is_symlink(),
            "the in-tree link itself is reproduced, not materialized"
        );
        assert!(
            link.join("pyproject.toml").exists(),
            "the in-tree relative reference resolves through the link to the staged target"
        );
        // The link resolves to the staged canonical position, so a resolver that canonicalizes
        // sees one identity for a target other members may also reference directly.
        let staged_target = copy
            .project
            .root
            .parent()
            .and_then(camino::Utf8Path::parent)
            .expect("copy has ancestor levels")
            .join("shared/lib");
        assert_eq!(
            std::fs::canonicalize(link.as_std_path()).expect("resolve staged link"),
            staged_target.as_std_path(),
        );
    }

    /// End to end: a lock's in-tree `directory = "vendor/mylib"` source sits under a directory that is
    /// marked as a cache, so the selective walk alone would drop its manifest from the copy. The uv
    /// adapter surfaces it as a root, the copy stages it at its project-relative position, and a
    /// scripted fake uv standing in for `uv lock` finds the distribution inside the copy.
    #[cfg(unix)]
    #[tokio::test]
    async fn uv_preview_copy_stages_an_in_tree_directory_source_under_a_pruned_dir() {
        use cooldown_core::ToolWrite as _;
        use std::os::unix::fs::PermissionsExt as _;
        let repo = tempfile::tempdir().expect("repo");
        let base = repo.path();
        std::fs::create_dir_all(base.join("app/vendor/mylib")).expect("mkdir");
        std::fs::write(base.join("app/vendor/CACHEDIR.TAG"), "").expect("write");
        std::fs::write(base.join("app/pyproject.toml"), "[project]").expect("write");
        std::fs::write(base.join("app/vendor/mylib/pyproject.toml"), "[project]").expect("write");
        let lock = indoc::indoc! {r#"
            version = 1
            revision = 3

            [[package]]
            name = "self"
            version = "0.1.0"
            source = { editable = "." }

            [[package]]
            name = "mylib"
            version = "0.1.0"
            source = { directory = "vendor/mylib" }
        "#};
        std::fs::write(base.join("app/uv.lock"), lock).expect("write lock");
        let root = camino::Utf8PathBuf::from_path_buf(
            std::fs::canonicalize(base.join("app")).expect("canonicalize fixture path"),
        )
        .expect("UTF-8 fixture path");
        let project = Project {
            root: root.clone(),
            kind: cooldown_uv::UV_ID,
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        let cache = tempfile::tempdir().expect("cache");
        let tool = cooldown_uv::UvTool::from_http(
            cooldown_registry::SharedHttp::new(
                cache.path(),
                cooldown_registry::HttpOptions::default(),
            )
            .expect("http client"),
        );

        let roots = tool
            .external_resolve_roots(&project)
            .await
            .expect("resolve roots");
        assert_eq!(
            roots,
            vec![root.join("vendor/mylib")],
            "the pruned-location directory source is surfaced as a root"
        );
        let copy =
            ProjectCopy::create(&project, &tool.resolve_inputs(), &roots).expect("copy project");
        assert!(
            copy.project
                .root
                .join("vendor/mylib/pyproject.toml")
                .exists(),
            "the copy stages the member's manifest at its project-relative position"
        );

        // A fake `uv lock` reading the lock's local sources from its working directory: it fails
        // exactly the way the real resolver does ("Distribution not found") when the vendored
        // manifest is missing from the copy.
        let fake_uv = base.join("fake-uv.sh");
        std::fs::write(
            &fake_uv,
            indoc::indoc! {r#"
                #!/bin/sh
                [ -f pyproject.toml ] || { echo "no project" >&2; exit 1; }
                [ -f uv.lock ] || { echo "no lock" >&2; exit 1; }
                [ -f vendor/mylib/pyproject.toml ] || {
                  echo "Distribution not found at: vendor/mylib" >&2; exit 1;
                }
                exit 0
            "#},
        )
        .expect("write fake uv");
        std::fs::set_permissions(&fake_uv, std::fs::Permissions::from_mode(0o755))
            .expect("mark fake uv executable");
        let status = std::process::Command::new(&fake_uv)
            .arg("lock")
            .current_dir(copy.project.root.as_std_path())
            .status()
            .expect("run fake uv");
        assert!(
            status.success(),
            "the copy's resolve finds the vendored distribution"
        );
    }

    /// An in-tree symlink to an in-tree directory needs no external roots: the project root
    /// itself anchors the mapping, so the link is recreated pointing at the target's
    /// copy-relative position and a lock reference through it resolves inside the copy instead of
    /// dangling.
    #[cfg(unix)]
    #[test]
    fn copy_recreates_an_in_tree_symlink_to_an_in_tree_target_without_external_roots() {
        let repo = tempfile::tempdir().expect("repo");
        let base = repo.path();
        std::fs::create_dir_all(base.join("app/pkgs/lib")).expect("mkdir");
        std::fs::create_dir_all(base.join("app/libs")).expect("mkdir");
        std::fs::write(base.join("app/pyproject.toml"), "[project]").expect("write");
        std::fs::write(base.join("app/pkgs/lib/pyproject.toml"), "[project]").expect("write");
        std::os::unix::fs::symlink(base.join("app/pkgs/lib"), base.join("app/libs/shared"))
            .expect("symlink");
        let root = camino::Utf8PathBuf::from_path_buf(
            std::fs::canonicalize(base.join("app")).expect("canonicalize fixture path"),
        )
        .expect("UTF-8 fixture path");
        let project = Project {
            root: root.clone(),
            kind: ToolId("test"),
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let copy =
            ProjectCopy::create(&project, &ResolveInputs::DEFAULT, &[]).expect("copy project");

        let link = copy.project.root.join("libs/shared");
        assert!(
            std::fs::symlink_metadata(link.as_std_path())
                .expect("link staged")
                .file_type()
                .is_symlink(),
            "the in-tree link itself is reproduced, not materialized or dropped"
        );
        assert!(
            link.join("pyproject.toml").exists(),
            "the reference through the link resolves to the copied in-tree target"
        );
        assert_eq!(
            std::fs::canonicalize(link.as_std_path()).expect("resolve staged link"),
            copy.project.root.join("pkgs/lib").as_std_path(),
            "the link points at the target's copy-relative position"
        );
    }

    /// A container layout's only shared ancestor may be the filesystem root itself — still a
    /// legitimate staging base, since only the declared roots are copied, never the whole
    /// filesystem.
    #[test]
    fn filesystem_root_is_a_legitimate_staging_ancestor() {
        assert_eq!(
            staging_ancestor(
                camino::Utf8Path::new("/app"),
                [camino::Utf8PathBuf::from("/deps")].iter()
            )
            .as_deref(),
            Some(camino::Utf8Path::new("/")),
        );
    }

    #[test]
    fn copied_project_rejects_a_manifest_outside_its_root() {
        let src = tempfile::tempdir().expect("src");
        let outside = tempfile::tempdir().expect("outside");
        let root = camino::Utf8PathBuf::from_path_buf(src.path().to_path_buf())
            .expect("UTF-8 source path");
        let manifest = camino::Utf8PathBuf::from_path_buf(outside.path().join("package.json"))
            .expect("UTF-8 manifest path");
        let project = Project {
            root,
            kind: ToolId("test"),
            manifest,
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let error = ProjectCopy::create(&project, &ResolveInputs::DEFAULT, &[])
            .err()
            .expect("an outside-root manifest must be rejected");

        std::assert_matches!(error, cooldown_core::CoreError::System(detail) if detail.contains("outside project root"));
    }

    /// What a tool made is recognized by what the tool writes into it, so a package of the same name
    /// stays (#490, #504).
    #[test]
    fn a_cache_is_pruned_by_its_marker_and_not_by_its_name() {
        let src = tempfile::tempdir().expect("src");
        let dest = tempfile::tempdir().expect("dest");
        for (directory, marker) in [
            ("target", Some("CACHEDIR.TAG")),
            ("tools/env", Some("pyvenv.cfg")),
            ("vendor", Some("modules.txt")),
            ("internal/target", None),
            ("internal/venv", None),
            ("internal/vendor", None),
            ("testdata/helper", None),
        ] {
            let directory = src.path().join(directory);
            std::fs::create_dir_all(&directory).expect("mkdir");
            std::fs::write(directory.join("go.mod"), "").expect("write");
            if let Some(marker) = marker {
                std::fs::write(directory.join(marker), "").expect("write");
            }
        }

        copy_project_tree(src.path(), dest.path(), &ResolveInputs::DEFAULT, None).expect("copy");

        let copied = |directory: &str| dest.path().join(directory).exists();
        for generated in ["target", "tools/env", "vendor"] {
            assert!(!copied(generated), "{generated}");
        }
        for package in [
            "internal/target",
            "internal/venv",
            "internal/vendor",
            "testdata/helper",
        ] {
            assert!(copied(&format!("{package}/go.mod")), "{package}");
        }
    }

    /// The skeleton copy reproduces the directory structure and the resolver inputs (manifests, locks,
    /// config) but NEVER the bulk source/data tree — the guarantee that keeps the throwaway probe cheap
    /// in a multi-gigabyte monorepo instead of cloning it into a tempdir.
    #[test]
    fn copies_only_resolver_inputs_not_the_full_tree() {
        let src = tempfile::tempdir().expect("src");
        let dest = tempfile::tempdir().expect("dest");
        let s = src.path();

        // Manifests / locks / config in a nested workspace — must be copied (the skeleton).
        std::fs::write(s.join("package.json"), "{}").expect("write");
        std::fs::write(s.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").expect("write");
        std::fs::write(s.join(".npmrc"), "registry=...\n").expect("write");
        std::fs::create_dir_all(s.join("packages/app")).expect("mkdir");
        std::fs::write(s.join("packages/app/package.json"), "{}").expect("write");

        // Bulk content — must NOT be copied.
        std::fs::write(s.join("packages/app/index.ts"), "export const x = 1;").expect("write");
        std::fs::write(s.join("model.bin"), vec![0u8; 4096]).expect("write");
        std::fs::write(s.join("README.md"), "# readme").expect("write");

        // Pruned dirs — never descended into.
        std::fs::create_dir_all(s.join("node_modules/foo")).expect("mkdir");
        std::fs::write(s.join("node_modules/foo/package.json"), "{}").expect("write");
        // Underscore dirs are legitimate package/source locations in several ecosystems, so they are
        // no longer pruned generically; bulk files inside them still do not match resolver inputs.
        std::fs::create_dir_all(s.join("_data/vol")).expect("mkdir");
        std::fs::write(s.join("_data/vol/blob"), vec![0u8; 4096]).expect("write");

        copy_project_tree(s, dest.path(), &ResolveInputs::DEFAULT, None).expect("copy");
        let d = dest.path();

        // The skeleton: structure + resolver inputs are present.
        assert!(d.join("package.json").exists(), "root manifest copied");
        assert!(d.join("pnpm-lock.yaml").exists(), "lockfile copied");
        assert!(d.join(".npmrc").exists(), "registry config copied");
        assert!(
            d.join("packages/app/package.json").exists(),
            "member manifest copied (structure preserved)"
        );

        // The bulk: source, data, docs are skipped.
        assert!(
            !d.join("packages/app/index.ts").exists(),
            "source not copied"
        );
        assert!(!d.join("model.bin").exists(), "data blob not copied");
        assert!(!d.join("README.md").exists(), "docs not copied");

        // Pruned dirs are not reproduced at all; underscore data is walked but bulk files are skipped.
        assert!(!d.join("node_modules").exists(), "node_modules pruned");
        assert!(
            !d.join("_data/vol/blob").exists(),
            "underscore data blob skipped"
        );
    }

    #[test]
    fn copies_resolver_config_below_pruned_dot_dirs() {
        let src = tempfile::tempdir().expect("src");
        let dest = tempfile::tempdir().expect("dest");
        let s = src.path();
        std::fs::create_dir_all(s.join(".cargo")).expect("mkdir");
        std::fs::write(s.join(".cargo/config.toml"), "[source.crates-io]\n").expect("write");
        std::fs::create_dir_all(s.join(".cargo/bin")).expect("mkdir");
        std::fs::write(s.join(".cargo/bin/cargo-helper"), "binary").expect("write");
        std::fs::create_dir_all(s.join(".yarn/releases")).expect("mkdir");
        std::fs::write(s.join(".yarn/releases/yarn-4.0.0.cjs"), "yarn").expect("write");
        std::fs::create_dir_all(s.join(".yarn/cache")).expect("mkdir");
        std::fs::write(s.join(".yarn/cache/left-pad.zip"), "cache").expect("write");
        std::fs::create_dir_all(s.join(".swiftpm/configuration")).expect("mkdir");
        std::fs::write(
            s.join(".swiftpm/configuration/registries.json"),
            "{\"registries\":{}}\n",
        )
        .expect("write");

        copy_project_tree(s, dest.path(), &ResolveInputs::DEFAULT, None).expect("copy");
        let d = dest.path();

        assert!(d.join(".cargo/config.toml").exists());
        assert!(!d.join(".cargo/bin/cargo-helper").exists());
        assert!(d.join(".yarn/releases/yarn-4.0.0.cjs").exists());
        assert!(!d.join(".yarn/cache/left-pad.zip").exists());
        assert!(d.join(".swiftpm/configuration/registries.json").exists());
    }

    /// `source_extensions` is opt-in per generic preview adapter.
    /// Go includes its source because resolution validates imports against it, while the
    /// declaration-only default does not.
    #[test]
    fn source_extensions_are_opt_in_per_tool() {
        let src = tempfile::tempdir().expect("src");
        let s = src.path();
        std::fs::write(s.join("go.mod"), "module example.com/x\n").expect("write");
        std::fs::create_dir_all(s.join("src")).expect("mkdir");
        std::fs::write(s.join("src/lib.go"), "package src\n").expect("write");
        std::fs::create_dir_all(s.join("_internal")).expect("mkdir");
        std::fs::write(s.join("_internal/helper.go"), "package internal\n").expect("write");

        // Go opts into `.go`, so its source is copied.
        let go_inputs = ResolveInputs {
            source_extensions: &["go"],
            ..ResolveInputs::DEFAULT
        };
        let dest = tempfile::tempdir().expect("dest");
        copy_project_tree(s, dest.path(), &go_inputs, None).expect("copy");
        assert!(dest.path().join("go.mod").exists());
        assert!(
            dest.path().join("src/lib.go").exists(),
            "Go copies .go source so resolution sees package imports"
        );
        assert!(
            dest.path().join("_internal/helper.go").exists(),
            "underscore source dirs are valid resolver input locations"
        );

        // The default (no source extensions) skips it.
        let dest_default = tempfile::tempdir().expect("dest");
        copy_project_tree(s, dest_default.path(), &ResolveInputs::DEFAULT, None).expect("copy");
        assert!(
            !dest_default.path().join("src/lib.go").exists(),
            "the declaration-only default never copies source"
        );
        assert!(
            !dest_default.path().join("_internal/helper.go").exists(),
            "underscore source still requires an opted-in source extension"
        );
    }

    /// A Maven project at `project` below a fresh directory, holding a `pom.xml` and an empty
    /// `markers/on`, with the adapter that previews it.
    #[cfg(unix)]
    fn maven_project() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Project,
        cooldown_maven::MavenTool,
    ) {
        let dir = tempfile::tempdir().expect("project dir");
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().join("project"))
            .expect("UTF-8 project path");
        std::fs::create_dir_all(root.join("markers")).expect("create markers");
        std::fs::write(root.join("pom.xml"), "<project/>").expect("write pom");
        std::fs::write(root.join("markers/on"), "").expect("write marker");
        let cache = tempfile::tempdir().expect("cache");
        let tool = cooldown_maven::MavenTool::from_http(
            cooldown_registry::SharedHttp::new(
                cache.path(),
                cooldown_registry::HttpOptions::default(),
            )
            .expect("http client"),
        );
        let project = Project {
            root: root.clone(),
            kind: cooldown_maven::maven::MAVEN_ID,
            manifest: root.join("pom.xml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };
        (dir, cache, project, tool)
    }

    /// A linked file in a directory the walk prunes reaches the preview at the path the adapter
    /// names, as its content, as Maven's own copy stages it: a profile that marker activates is
    /// active in the preview too.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_linked_marker_below_a_pruned_directory_keeps_its_path() {
        let (_dir, _cache, project, tool) = maven_project();
        std::fs::create_dir(project.root.join(".mvn")).expect("create .mvn");
        std::os::unix::fs::symlink("../markers/on", project.root.join(".mvn/extra.enabled"))
            .expect("link the marker");

        let copy = ProjectCopy::for_preview(&project, &tool)
            .await
            .expect("copy project");

        let marker = std::fs::symlink_metadata(copy.project.root.join(".mvn/extra.enabled"))
            .expect("the marker is in the copy");
        assert!(marker.is_file());
    }

    /// A root spelled through `..` leaves the project, so it is staged at its canonical position
    /// rather than joined below the copy, where `..` would write outside the scratch directory.
    #[test]
    fn a_root_that_climbs_out_of_the_project_stays_in_the_scratch() {
        let repo = tempfile::tempdir().expect("repo");
        let base = camino::Utf8PathBuf::from_path_buf(
            std::fs::canonicalize(repo.path()).expect("canonicalize"),
        )
        .expect("UTF-8 fixture path");
        let root = base.join("app");
        std::fs::create_dir_all(&root).expect("mkdir");
        std::fs::write(root.join("pyproject.toml"), "[project]").expect("write");
        std::fs::write(base.join("shared.yml"), "shared").expect("write");
        let project = Project {
            root: root.clone(),
            kind: ToolId("test"),
            manifest: root.join("pyproject.toml"),
            exclude_newer: None,
            exclude_newer_package: std::collections::BTreeMap::new(),
            generated_members: cooldown_core::GeneratedMembers::undeclared(),
        };

        let copy = ProjectCopy::create(
            &project,
            &ResolveInputs::DEFAULT,
            &[root.join("../shared.yml")],
        )
        .expect("copy project");

        assert!(
            copy.project.root.ends_with("app"),
            "the project sits below its staged ancestor: {}",
            copy.project.root
        );
        let staged = copy
            .project
            .root
            .parent()
            .expect("the copy has its ancestor level")
            .join("shared.yml");
        assert!(
            staged.is_file(),
            "the root is staged beside the project: {staged}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn uv_preview_copies_linked_and_malformed_files() -> color_eyre::eyre::Result<()> {
        let repo = tempfile::tempdir()?;
        let base = camino::Utf8Path::from_path(repo.path()).unwrap();
        let root = base.join("studio/app");
        std::fs::create_dir_all(&root)?;
        std::fs::write(root.join("uv.lock"), "version = 1")?;
        std::fs::write(root.join("pyproject.toml"), "[project]")?;
        std::fs::write(base.join("pyproject.toml"), "invalid [")?;
        let settings = r#"exclude-newer = "2024-01-01""#;
        std::fs::write(base.join("settings"), settings)?;
        std::os::unix::fs::symlink("../settings", base.join("studio/uv.toml"))?;
        let project = Project::detected(
            root.clone(),
            cooldown_uv::UV_ID,
            root.join("pyproject.toml"),
        );
        let tool = cooldown_uv::UvTool::from_http(cooldown_registry::SharedHttp::new(
            repo.path(),
            cooldown_registry::HttpOptions::default(),
        )?);
        let copy = ProjectCopy::for_preview(&project, &tool).await?;
        assert_eq!(
            std::fs::read_to_string(copy.project.root.join("../uv.toml"))?,
            settings
        );
        assert_eq!(
            std::fs::read_to_string(copy.project.root.join("../../pyproject.toml"))?,
            "invalid ["
        );
        Ok(())
    }

    /// A link to a directory fails the preview as it fails Maven's own copy, rather than leaving
    /// the preview to resolve without it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_linked_directory_fails_the_preview() {
        let (_dir, _cache, project, tool) = maven_project();
        std::os::unix::fs::symlink("markers", project.root.join("linked")).expect("link");

        let copy = ProjectCopy::for_preview(&project, &tool).await;

        assert!(
            matches!(&copy, Err(cooldown_core::CoreError::System(detail)) if detail.starts_with("linked ")),
            "{:?}",
            copy.err()
        );
    }
}
