//! The files pip reads for a requirements file: the file itself and what its `-r` and `-c` lines
//! include.

use camino::{Utf8Path, Utf8PathBuf};
use std::collections::HashSet;

/// One file pip reads for a requirements file.
pub(crate) struct RequirementsFile {
    /// The file's path, joined from the paths of the files that include it.
    pub(crate) path: Utf8PathBuf,
    pub(crate) content: std::io::Result<String>,
}

/// The files of `starts` and every file they include, each once.
pub(crate) fn tree(starts: impl IntoIterator<Item = Utf8PathBuf>) -> Vec<RequirementsFile> {
    let mut files = Vec::new();
    // Includes are cycle-checked on the canonical path, so `a -r ./a` terminates instead of
    // growing `dir/./a` forever.
    let mut visited = HashSet::new();
    let mut pending: Vec<Utf8PathBuf> = starts.into_iter().collect();
    while let Some(path) = pending.pop() {
        let canonical = path.canonicalize_utf8().unwrap_or_else(|_| path.clone());
        if !visited.insert(canonical) {
            continue;
        }
        let content = std::fs::read_to_string(&path);
        for raw in content.iter().flat_map(|content| content.lines()) {
            let line = raw.split('#').next().unwrap_or("").trim();
            if let Some(target) = crate::lock::line_include_target(line) {
                // pip resolves an include relative to the file containing it.
                pending.push(path.parent().unwrap_or(Utf8Path::new("")).join(target));
            }
        }
        files.push(RequirementsFile { path, content });
    }
    files
}
