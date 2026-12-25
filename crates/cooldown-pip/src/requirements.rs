//! The files pip reads for a requirements file: the file itself and what its `-r` and `-c` lines
//! include.

use crate::lock::{Include, line_includes};
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_adapter_util::{canonical_path, lexically_normal};
use cooldown_core::CoreError;
use std::collections::HashSet;

/// One file pip reads for a requirements file.
pub(crate) struct RequirementsFile {
    /// The file's path, joined from the paths of the files that include it.
    pub(crate) path: Utf8PathBuf,
    pub(crate) content: std::io::Result<String>,
    /// Whether only `-c` lines lead here, so the file limits versions and requires nothing.
    pub(crate) constrains: bool,
}

/// The files of `starts` and every file they include, each once.
pub(crate) fn tree(starts: impl IntoIterator<Item = Utf8PathBuf>) -> Vec<RequirementsFile> {
    let mut files = Vec::new();
    // Includes are cycle-checked on the canonical path, so `a -r ./a` terminates instead of
    // growing `dir/./a` forever.
    let mut visited = HashSet::new();
    let mut required: Vec<Utf8PathBuf> = starts.into_iter().collect();
    let mut constraining = Vec::new();
    loop {
        // A file that is both required and a constraint requires its pins.
        let (path, constrains) = match (required.pop(), &mut constraining) {
            (Some(path), _) => (path, false),
            (None, constraining) => match constraining.pop() {
                Some(path) => (path, true),
                None => return files,
            },
        };
        let canonical = path.canonicalize_utf8().unwrap_or_else(|_| path.clone());
        if !visited.insert(canonical) {
            continue;
        }
        let content = std::fs::read_to_string(&path);
        // pip resolves an include relative to the file containing it.
        let beside = |target: &str| path.parent().unwrap_or(Utf8Path::new("")).join(target);
        for line in content.iter().flat_map(|content| content.lines()) {
            let line = line.split('#').next().unwrap_or("").trim();
            for include in line_includes(line) {
                match include {
                    Include::Requirements(target) if !constrains => required.push(beside(target)),
                    Include::Requirements(target) | Include::Constraints(target) => {
                        constraining.push(beside(target));
                    }
                }
            }
        }
        files.push(RequirementsFile {
            path,
            content,
            constrains,
        });
    }
}

/// The text of the requirements file at `start` and of every file it includes with `-r`.
///
/// A file included from a URL is left out.
///
/// # Errors
///
/// Returns [`CoreError::Filesystem`] when a file cannot be read, since pip refuses to install
/// without it.
pub(crate) fn required(start: &Utf8Path) -> Result<Vec<(Utf8PathBuf, String)>, CoreError> {
    tree([start.to_owned()])
        .into_iter()
        .filter(|file| !file.constrains && !file.path.as_str().contains("://"))
        .map(|RequirementsFile { path, content, .. }| match content {
            Ok(content) => Ok((path, content)),
            Err(error) => Err(CoreError::Filesystem(format!("{path}: {error}"))),
        })
        .collect()
}

/// The files of [`required`] that lie in the project at `root`, relative to it.
///
/// They are spelled as the include lines spell them, so whoever writes one sees a symbolic link in
/// its path.
///
/// # Errors
///
/// Returns [`CoreError::Filesystem`] when a file cannot be read, or when a `..` behind a symbolic
/// link leads elsewhere than its spelling says.
pub(crate) fn in_project(root: &Utf8Path, start: &str) -> Result<Vec<Utf8PathBuf>, CoreError> {
    let project = lexically_normal(root);
    let mut files = Vec::new();
    for (path, _) in required(&root.join(start))? {
        let spelled = lexically_normal(&path);
        let Ok(relative) = spelled.strip_prefix(&project) else {
            continue;
        };
        if canonical_path(&path).ok() != canonical_path(&spelled).ok() {
            return Err(CoreError::Filesystem(format!(
                "{path}: a `..` behind a symbolic link is not supported"
            )));
        }
        files.push(relative.to_owned());
    }
    Ok(files)
}
