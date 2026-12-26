//! The versions one module's own requirements lead to, from `go mod graph`.
//!
//! In a workspace `go` selects one version per dependency for all of its modules together, and
//! `go list -m all` prints that.
//! The graph keeps them apart: it has the requirements of each module's `go.mod`, and of every
//! dependency these reach.

use crate::semver;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

/// The graph `go mod graph` prints, as seen from one of its main modules.
pub(crate) struct ModuleGraph<'g> {
    /// The highest version of each dependency that the module reaches.
    reached: HashMap<&'g str, &'g str>,
    /// The highest version of each dependency that a dependency of the module requires.
    floors: HashMap<&'g str, &'g str>,
    /// What the `go.mod` files of all main modules require, as `path@version`.
    required: HashSet<&'g str>,
}

impl<'g> ModuleGraph<'g> {
    /// Reads the output of `go mod graph` from the view of the main module `main`.
    ///
    /// Each line is a module and one it requires, as `path@version`, or the path alone for a main
    /// module.
    pub(crate) fn of(main: &'g str, output: &'g str) -> Self {
        let mut requirements: HashMap<&str, Vec<&str>> = HashMap::new();
        for (module, required) in output.lines().filter_map(|line| line.split_once(' ')) {
            requirements.entry(module).or_default().push(required);
        }
        let mut graph = Self {
            reached: HashMap::new(),
            floors: HashMap::new(),
            required: requirements
                .iter()
                .filter(|(module, _)| !module.contains('@'))
                .flat_map(|(_, required)| required.iter().copied())
                .collect(),
        };
        let mut open = vec![main];
        while let Some(module) = open.pop() {
            // Taken out, so a module that several require is walked once.
            for required in requirements.remove(module).unwrap_or_default() {
                let Some((path, version)) = required.split_once('@') else {
                    continue;
                };
                raise(&mut graph.reached, path, version);
                if module != main {
                    raise(&mut graph.floors, path, version);
                }
                open.push(required);
            }
        }
        graph
    }

    /// The version of `path` that the module gets on its own, or `None` if it does not reach it.
    pub(crate) fn version(&self, path: &str) -> Option<&'g str> {
        self.reached.get(path).copied()
    }

    /// The version of `path` that the dependencies of the module require at least.
    pub(crate) fn floor(&self, path: &str) -> Option<&'g str> {
        self.floors.get(path).copied()
    }

    /// Whether the `go.mod` of a main module requires `path` at `version`.
    pub(crate) fn is_required(&self, path: &str, version: &str) -> bool {
        self.required.contains(format!("{path}@{version}").as_str())
    }
}

fn raise<'g>(versions: &mut HashMap<&'g str, &'g str>, path: &'g str, version: &'g str) {
    let highest = versions.entry(path).or_insert(version);
    if semver::compare(version, highest) == Ordering::Greater {
        *highest = version;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;

    /// Each module of a workspace gets the versions its own requirements reach, whatever a sibling
    /// requires.
    #[test]
    fn a_module_sees_only_what_it_reaches() {
        let output = indoc! {"
            example.com/a example.com/dep@v1.1.0
            example.com/a example.com/only-a@v1.0.0
            example.com/b example.com/dep@v1.0.0
            example.com/b example.com/tool@v1.0.0
            example.com/tool@v1.0.0 example.com/dep@v0.9.0
            example.com/tool@v1.0.0 example.com/deep@v1.0.0
            example.com/deep@v1.0.0 example.com/tool@v0.9.0
            example.com/only-a@v1.0.0 example.com/deep@v1.2.0
        "};

        let a = ModuleGraph::of("example.com/a", output);
        assert_eq!(a.version("example.com/dep"), Some("v1.1.0"));
        assert_eq!(a.floor("example.com/dep"), None);
        assert_eq!(a.version("example.com/tool"), None);

        let b = ModuleGraph::of("example.com/b", output);
        assert_eq!(b.version("example.com/dep"), Some("v1.0.0"));
        assert_eq!(b.floor("example.com/dep"), Some("v0.9.0"));
        assert_eq!(b.version("example.com/deep"), Some("v1.0.0"));
        assert_eq!(b.version("example.com/only-a"), None);
        // The requirements of the whole workspace, but not those of a dependency
        assert!(b.is_required("example.com/dep", "v1.1.0"));
        assert!(!b.is_required("example.com/deep", "v1.2.0"));
    }
}
