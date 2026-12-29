//! The committed `.cooldown-baseline.toml`: currently-young deps recorded as **acknowledged**, so a
//! full-graph `check` can be adopted in an existing repo without a wall of pre-existing violations.
//!
//! Each entry is fully scoped — `(tool, project, package, version, registry)` — so the same
//! young version reintroduced in another project later is not silently grandfathered. A clean
//! ratchet: baseline once, then the set only shrinks.

use super::FetchedRelease;
use cooldown_core::{CoreError, Dependency};
use cooldown_toml_util::read_toml_file;
use jiff::Timestamp;
use jiff::civil::Date;
use std::collections::HashSet;
use std::sync::Arc;

/// The committed baseline file name (`.cooldown-baseline.toml`), resolved against the repo root.
pub const BASELINE_FILE: &str = ".cooldown-baseline.toml";

/// One acknowledged entry: a currently-young pin recorded so `check` does not flag it.
///
/// The acknowledgement is keyed on the full scope `(tool, project, package, version,
/// registry)`; the remaining fields are advisory metadata for human review.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AckEntry {
    /// The tool token (e.g. `"go"`, `"cargo"`, `"uv"`).
    pub tool: String,
    /// The project path relative to the repo root.
    pub project: String,
    /// The package name as the tool reports it.
    pub package: String,
    /// The acknowledged version; a version change drops the acknowledgement (the ratchet).
    pub version: String,
    /// The registry the package resolves to, when the tool distinguishes registries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    /// The version's publish time at the moment it was recorded (advisory).
    #[serde(
        rename = "published-at",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub published_at: Option<String>,
    /// The resolved cooldown window in days at the moment it was recorded (advisory).
    #[serde(
        rename = "window-days",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub window_days: Option<f64>,
    /// A human-readable note explaining why the entry exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// An ISO-8601 date after which the acknowledgement no longer applies; an unparsable value errs
    /// toward keeping the entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
}

impl AckEntry {
    /// Does this entry match a pin's full scope?
    fn matches(
        &self,
        tool: &str,
        project: &str,
        package: &str,
        version: &str,
        registry: Option<&str>,
    ) -> bool {
        self.tool == tool
            && self.project == project
            && self.package == package
            && self.version == version
            && self.registry.as_deref() == registry
    }

    /// Whether `other` acknowledges the same pin of the same project.
    fn is_same_pin(&self, other: &AckEntry) -> bool {
        self.matches(
            &other.tool,
            &other.project,
            &other.package,
            &other.version,
            other.registry.as_deref(),
        )
    }

    /// Whether the entry is still in force at `now` (its `until` has not passed).
    fn in_force(&self, now: Timestamp) -> bool {
        match &self.until {
            None => true,
            Some(s) => match s.parse::<Date>() {
                Ok(until) => {
                    let today = now.to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
                    until >= today
                }
                Err(_) => true, // unparsable `until` errs on the side of keeping the ack
            },
        }
    }
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct BaselineToml {
    #[serde(default, rename = "acknowledged")]
    acknowledged: Vec<AckEntry>,
}

/// The loaded baseline set: every acknowledged pin from the committed file.
#[derive(Debug, Default, Clone)]
pub struct Baseline {
    /// The acknowledged entries, in file order.
    pub entries: Vec<AckEntry>,
}

impl Baseline {
    /// Load from a file, or an empty set if it does not exist.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Config`] if the file exists but is not valid baseline TOML, or
    /// [`CoreError::Filesystem`] if it exists but cannot be read. A missing file is not an error.
    pub fn load(path: &camino::Utf8Path) -> Result<Self, CoreError> {
        let parsed = read_toml_file::<BaselineToml>(path, "baseline file")?;
        Ok(match parsed {
            Some(parsed) => Baseline {
                entries: parsed.acknowledged,
            },
            None => Baseline::default(),
        })
    }

    /// Whether a pin is acknowledged: an exact `(tool, project, package, version, registry)`
    /// match that is still in force.
    #[must_use]
    pub fn is_acknowledged(
        &self,
        tool: &str,
        project: &str,
        package: &str,
        version: &str,
        registry: Option<&str>,
        now: Timestamp,
    ) -> bool {
        self.entries
            .iter()
            .any(|e| e.matches(tool, project, package, version, registry) && e.in_force(now))
    }

    /// The baseline with the young pins of `scan` it lacks, and without the entries `scan` found
    /// stale when `prune` is set.
    #[must_use]
    pub fn updated(&self, scan: &BaselineScan, prune: bool) -> Baseline {
        let mut entries = self.entries.clone();
        if prune {
            entries.retain(|entry| !scan.stale.iter().any(|stale| stale.is_same_pin(entry)));
        }
        for young in &scan.young {
            if !entries.iter().any(|entry| entry.is_same_pin(young)) {
                entries.push(young.clone());
            }
        }
        Baseline { entries }
    }

    /// Serialize to the committed TOML format, with a generated header comment.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Serialization`] if the entries cannot be serialized to TOML.
    pub fn to_toml(&self) -> Result<String, CoreError> {
        let header =
            "# .cooldown-baseline.toml \u{2014} generated by `cooldown baseline`; review in PRs\n";
        let body = toml::to_string_pretty(&BaselineToml {
            acknowledged: self.entries.clone(),
        })
        .map_err(|e| CoreError::Serialization(format!("serialize baseline: {e}")))?;
        Ok(format!("{header}{body}"))
    }

    /// Write the baseline to `path` in the committed TOML format.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Serialization`] if serialization fails, or
    /// [`CoreError::Filesystem`] if the file cannot be written.
    pub fn save(&self, path: &camino::Utf8Path) -> Result<(), CoreError> {
        cooldown_core::fs::atomic_write(path.as_std_path(), self.to_toml()?.as_bytes())
    }
}

/// One pin of a project, as a baseline entry names it.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Pin {
    package: String,
    version: String,
    registry: Option<String>,
}

impl From<&Dependency> for Pin {
    fn from(dep: &Dependency) -> Self {
        Pin {
            package: dep.package.name.clone(),
            version: dep.current.to_string(),
            registry: dep.package.registry.clone(),
        }
    }
}

impl From<&AckEntry> for Pin {
    fn from(entry: &AckEntry) -> Self {
        Pin {
            package: entry.package.clone(),
            version: entry.version.clone(),
            registry: entry.registry.clone(),
        }
    }
}

impl crate::app::Workspace {
    /// The currently-young pins across the resolved graph, as baseline entries (the set
    /// `cooldown baseline` records as acknowledged), and the acknowledged entries that are stale,
    /// plus the advisory diagnostics gathered on the way.
    ///
    /// The diagnostics are returned rather than dropped: a failed feed means the pins were
    /// evaluated against their ordinary windows, so an acknowledgement may be persisted for a
    /// security fix the advised gate would have passed — the caller must say so.
    ///
    /// # Errors
    ///
    /// Returns the [`CoreError`] from a tool adapter if a project's dependency graph cannot be
    /// enumerated or a pin's release cannot be looked up, since nobody knows then whether that pin
    /// belongs in the baseline.
    pub async fn baseline_entries(&self, opts: &super::RunOpts) -> Result<BaselineScan, CoreError> {
        // Every project is read under a shared lease, so the tools' lanes overlap freely.
        let lanes = self.lanes(opts, super::lanes::LaneAccess::Shared);
        let run = self.owned_run(opts);
        let projects = lanes
            .run(|pctx| {
                let (run, pctx) = (Arc::clone(&run), pctx.clone());
                async move { run.workspace.baseline_project(&pctx, &run.opts).await }
            })
            .await;
        let mut scan = BaselineScan::default();
        // Every lane runs to completion; the first failing project in scoped order then decides
        // the result, so the error a run reports never depends on which lane finished first.
        for project in projects {
            let mut project = project?;
            scan.young.append(&mut project.young);
            scan.stale.append(&mut project.stale);
            scan.diagnostics.append(&mut project.diagnostics);
        }
        // Pins are fetched concurrently (`buffer_unordered`); sort so the written baseline file is
        // stable (no spurious diffs when re-running `cooldown baseline`).
        scan.young.sort_by(|a, b| {
            a.project
                .cmp(&b.project)
                .then_with(|| a.package.cmp(&b.package))
                .then_with(|| a.version.cmp(&b.version))
        });
        Ok(scan)
    }

    /// The young pins and stale entries of one project, with the advisory diagnostics gathered
    /// judging them.
    async fn baseline_project(
        &self,
        pctx: &super::ProjectCtx,
        opts: &super::RunOpts,
    ) -> Result<BaselineScan, CoreError> {
        use cooldown_core::{DepScope, Status, check_pin_advised};

        let mut scan = BaselineScan::default();
        let progress = opts.progress.project(pctx.tool, pctx.rel_path.as_str());
        progress.phase("resolving dependency graph");
        let Some(adapter) = self.adapter(pctx.tool) else {
            return Ok(scan);
        };
        let read_guard = self.project_read_guard(pctx).await?;
        let locked = adapter
            .locked_dependencies(&pctx.project, DepScope::Graph)
            .await?;
        // The pins an entry may still stand for: all the lock holds, those the run's selection
        // leaves out included, until one is found old enough.
        let mut standing: HashSet<Pin> = locked.iter().map(Pin::from).collect();
        let scoped = self
            .scope_read_dependencies(adapter, pctx, opts, locked)
            .await?;
        scan.diagnostics.extend(scoped.notices);
        let mut deps = scoped.deps;
        // The lease covers the project read above; what follows reads no project file.
        // ast-grep-ignore: no-explicit-drop
        drop(read_guard);
        // Identities must be adapter-confirmed before they are queried, matched, or
        // counted (see `ToolRead::confirm_advisory_identities`) — only when the feed runs.
        if super::advisories::advisory_fetch_policy(pctx).is_some() {
            adapter
                .confirm_advisory_identities(&pctx.project, &mut deps)
                .await;
        }
        let fctx = Self::fetch_context(pctx, opts);
        let rctx = Self::resolve_ctx(pctx, opts);
        // Advised like `check`: a pin the advised gate passes (a security fix under its
        // shortened window) must not be baselined — the baseline would outlive the
        // shortened hold for no reason.
        // A feed failure therefore changes what gets written, so its diagnostics travel
        // back to the caller instead of being dropped.
        // Route through the cache-backed fetch — the only locked-release path — so a package
        // shared with other commands/projects this run is not re-fetched.
        let advisory_fetch = self.fetch_project_advisories(
            adapter,
            pctx,
            pctx.rel_path.as_str(),
            super::advisories::AdvisoryPackages::from_deps(&deps),
            opts,
            &progress,
        );
        let release_fetch =
            self.fetch_locked_releases(adapter, deps, &fctx, &progress, opts.fanout());
        let (outcome, mut fetched) = tokio::join!(advisory_fetch, release_fetch);
        let advisories = outcome.record_flat(&mut scan.diagnostics);
        // The lookups finish in any order, and the error of a failed run must not depend on it.
        fetched.sort_by_cached_key(|row| {
            let Dependency {
                package, current, ..
            } = &row.dependency;
            (
                package.name.clone(),
                current.to_string(),
                package.registry.clone(),
            )
        });

        for FetchedRelease {
            dependency: dep,
            result,
        } in fetched
        {
            let locked = result?;
            let advised = advisories
                .as_ref()
                .and_then(|project| project.classify(adapter, &dep, std::slice::from_ref(&locked)));
            let advisory_ctx = advised
                .as_ref()
                .map(super::advisories::ClassifiedAdvisories::context);
            let pv = check_pin_advised(
                &dep,
                &locked,
                advisory_ctx.as_ref(),
                &pctx.policy.layers,
                &rctx,
                self.now(),
            );
            match pv.status {
                Status::CurrentInCooldown => scan.young.push(AckEntry {
                    tool: pctx.tool.as_str().to_string(),
                    project: pctx.rel_path.to_string(),
                    package: dep.package.name.clone(),
                    version: dep.current.to_string(),
                    registry: dep.package.registry.clone(),
                    published_at: pv.published_at.map(|p| p.to_string()),
                    window_days: Some(super::round2(pv.window.effective_min_age_days(self.now()))),
                    reason: Some("recorded by `cooldown baseline`".to_string()),
                    until: None,
                }),
                Status::UpToDate => {
                    standing.remove(&Pin::from(&dep));
                }
                // An unknown age or an `allow` rule does not make the pin old enough.
                _ => {}
            }
        }
        scan.stale = self
            .baseline
            .entries
            .iter()
            .filter(|entry| {
                entry.tool == pctx.tool.as_str() && entry.project == pctx.rel_path.as_str()
            })
            .filter(|entry| Self::package_in_scope(opts, &entry.package))
            .filter(|entry| !standing.contains(&Pin::from(*entry)))
            .cloned()
            .collect();
        Ok(scan)
    }
}

/// The result of scanning for young pins: the entries to acknowledge and those to drop, plus the
/// advisory diagnostics gathered while evaluating them.
///
/// An advisory failure is reported as a warning rather than swallowed: the pins were then
/// evaluated against their ordinary windows, so the written baseline can acknowledge a pin the
/// advised `check` gate would have passed on its own.
#[derive(Debug, Default)]
pub struct BaselineScan {
    /// The young pins, sorted for a stable file.
    pub young: Vec<AckEntry>,
    /// The acknowledged entries whose project this run read, and whose version it found gone from
    /// the lock or old enough.
    pub stale: Vec<AckEntry>,
    /// Advisory-feed diagnostics gathered during the scan (surfaced as warnings).
    pub diagnostics: Vec<cooldown_core::Diagnostic>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Timestamp {
        "2026-06-17T00:00:00Z".parse().unwrap()
    }

    fn entry() -> AckEntry {
        AckEntry {
            tool: "go".into(),
            project: "services/api".into(),
            package: "k8s.io/api".into(),
            version: "0.36.2".into(),
            registry: Some("proxy.golang.org".into()),
            published_at: None,
            window_days: Some(14.0),
            reason: None,
            until: None,
        }
    }

    #[test]
    fn exact_scope_match_only() {
        let b = Baseline {
            entries: vec![entry()],
        };
        assert!(b.is_acknowledged(
            "go",
            "services/api",
            "k8s.io/api",
            "0.36.2",
            Some("proxy.golang.org"),
            now()
        ));
        // Different project → NOT grandfathered.
        assert!(!b.is_acknowledged(
            "go",
            "services/other",
            "k8s.io/api",
            "0.36.2",
            Some("proxy.golang.org"),
            now()
        ));
        // Different version → not matched (ratchet: version change drops the ack).
        assert!(!b.is_acknowledged(
            "go",
            "services/api",
            "k8s.io/api",
            "0.36.3",
            Some("proxy.golang.org"),
            now()
        ));
    }

    #[test]
    fn expired_until_drops_ack() {
        let mut e = entry();
        e.until = Some("2026-01-01".into());
        let b = Baseline { entries: vec![e] };
        assert!(!b.is_acknowledged(
            "go",
            "services/api",
            "k8s.io/api",
            "0.36.2",
            Some("proxy.golang.org"),
            now()
        ));
    }

    #[test]
    fn roundtrip_toml() {
        let b = Baseline {
            entries: vec![entry()],
        };
        let s = b.to_toml().unwrap();
        let back = toml::from_str::<BaselineToml>(&s).unwrap();
        assert_eq!(back.acknowledged.len(), 1);
        assert_eq!(back.acknowledged[0].package, "k8s.io/api");
    }
}
