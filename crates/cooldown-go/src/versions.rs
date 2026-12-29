//! Offline replay of Go's version lists across projects and their preview copies.

use crate::gomod::{GoModFacts, ModuleVersion, ReplaceJson};
use crate::proxy::ProxySettings;
use cooldown_core::{CoreError, Result};
use cooldown_registry::{CacheEntry, cache};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

/// The versions that Go lists for each module asked for, or `None` where it gave no answer.
pub(crate) type GoVersions = HashMap<String, Option<Vec<String>>>;

#[derive(Default)]
pub(crate) struct VersionRules {
    by_path: HashMap<String, BTreeSet<Rule>>,
}

// Go adds versions named by member replacements only.
// Both kinds of replacement can change which retractions Go reads.
#[derive(serde::Serialize, PartialEq, Eq, PartialOrd, Ord)]
enum Rule {
    Exclude(String),
    Replace(Option<String>, ModuleVersion),
    WorkReplace(Option<String>, ModuleVersion),
}

impl VersionRules {
    pub(crate) fn module(&mut self, facts: GoModFacts) {
        for excluded in facts.excludes {
            if let Some(version) = excluded.version {
                self.by_path
                    .entry(excluded.path)
                    .or_default()
                    .insert(Rule::Exclude(version));
            }
        }
        for rule in facts.replaces {
            self.by_path
                .entry(rule.old.path)
                .or_default()
                .insert(Rule::Replace(rule.old.version, rule.new));
        }
    }

    pub(crate) fn workspace(&mut self, rules: Vec<ReplaceJson>) {
        for rule in rules {
            self.by_path
                .entry(rule.old.path)
                .or_default()
                .insert(Rule::WorkReplace(rule.old.version, rule.new));
        }
    }

    pub(crate) fn key(&self, proxy: &ProxySettings, module: &str) -> Result<String> {
        // The cache stores only the fingerprint of a non-URL key, including proxy credentials.
        serde_json::to_string(&(
            "go list -m -versions",
            &proxy.goproxy,
            &proxy.gonoproxy,
            module,
            self.by_path.get(module),
        ))
        .map_err(|err| CoreError::Serialization(format!("Go version list key: {err}")))
    }
}

pub(crate) fn read(dir: &Path, key: &str) -> Option<Vec<String>> {
    let entry = cache::read_entry(dir, key)?;
    serde_json::from_str(&entry.body).ok()
}

pub(crate) fn save(dir: &Path, key: &str, versions: &[String]) -> Result<()> {
    let body = serde_json::to_string(versions)
        .map_err(|err| CoreError::Serialization(format!("Go version list: {err}")))?;
    let entry = CacheEntry {
        fetched_at: jiff::Timestamp::now().to_string(),
        etag: None,
        status: 200,
        body,
        request_body: None,
        last_modified: None,
    };
    cache::write_entry(dir, key, &entry)
}
