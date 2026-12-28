//! cooldown's resolution windows in uv's own spelling.
//!
//! Only the trial resolve uses these arguments.
//! uv records every cutoff in the lock, so the final resolve and check take their settings
//! from uv itself.

use crate::native::normalize_name;
use cooldown_core::{Plan, Project, WindowSpec, window_exclude_newer};
use jiff::Timestamp;
use std::collections::{BTreeMap, BTreeSet};

/// One package's resolution cutoff, as uv's `exclude-newer-package` spells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageCutoff {
    /// The package resolves against this cutoff: a relative span (`"3 days"`) or an RFC 3339
    /// instant for a freeze, rendered by [`window_exclude_newer`].
    Cutoff(String),
    /// The package resolves without any cutoff (uv's `false`): a `0d`, `latest`, or `allow`
    /// package must not stay under the project's default window.
    Disabled,
}

impl PackageCutoff {
    /// The cutoff for an effective window.
    #[must_use]
    pub fn from_window(window: &WindowSpec) -> Self {
        window_exclude_newer(window).map_or(PackageCutoff::Disabled, PackageCutoff::Cutoff)
    }

    /// The value of a `NAME=VALUE` `--exclude-newer-package` argument.
    #[must_use]
    pub fn as_arg(&self) -> &str {
        match self {
            PackageCutoff::Cutoff(cutoff) => cutoff,
            PackageCutoff::Disabled => "false",
        }
    }

    /// The value of the package's entry in an `exclude-newer-package` table.
    #[must_use]
    pub fn to_toml(&self) -> toml_edit::Value {
        match self {
            PackageCutoff::Cutoff(cutoff) => cutoff.as_str().into(),
            PackageCutoff::Disabled => false.into(),
        }
    }
}

/// The per-package cutoffs uv can carry for `windows`, keyed by package name.
///
/// Only a name already in PEP 503 normal form is kept.
/// `uv.lock` records normalized names, so that is the only spelling of a `package` selector the
/// cooldown gate ever matches; carrying `Foo_Bar` as `foo-bar` would exempt a package the gate
/// itself does not.
/// The rule also drops names that are not Python package names at all, such as a global
/// `[package."@scope/pkg"]` meant for npm.
#[must_use]
pub fn package_cutoffs(windows: &BTreeMap<String, WindowSpec>) -> BTreeMap<String, PackageCutoff> {
    windows
        .iter()
        .filter(|(name, _)| is_normalized_name(name))
        .map(|(name, window)| (name.clone(), PackageCutoff::from_window(window)))
        .collect()
}

/// Whether `name` is a Python package name in PEP 503 normal form (`onnxruntime`, `types-pyyaml`).
fn is_normalized_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && normalize_name(name) == name
}

/// The instant before which `cutoff` admits releases at `now`: an RFC 3339 instant as it is, or
/// a relative span back from `now`.
pub(crate) fn cutoff_at(cutoff: &str, now: Timestamp) -> Option<Timestamp> {
    if let Ok(instant) = cutoff.parse::<Timestamp>() {
        return Some(instant);
    }
    // The shared parser drops the sub-second units that uv keeps, so a span with any is left
    // unread rather than compared inexactly.
    let precise: jiff::Span = cutoff.trim().parse().ok()?;
    if precise.get_milliseconds() != 0
        || precise.get_microseconds() != 0
        || precise.get_nanoseconds() != 0
    {
        return None;
    }
    let span = cooldown_core::duration::parse_duration(cutoff).ok()?;
    now.checked_sub(span).ok()
}

/// Keep the policy spelling for diagnostics. A trial instant alone looks like a freeze.
pub(crate) fn for_package(project: &Project, name: &str) -> Option<String> {
    match project.exclude_newer_package.get(name) {
        Some(window) => window_exclude_newer(window),
        None => project.exclude_newer.clone(),
    }
}

/// The cutoff arguments of a trial resolve, which switch the cutoff of `undated` packages off.
pub(crate) fn args(project: &Project, plan: &Plan, undated: &BTreeSet<String>) -> Vec<String> {
    // An upgrade can introduce a package that needs its own window to resolve.
    let mut packages = package_cutoffs(&project.exclude_newer_package);
    // A retry keeps the original plan's cutoffs, including targets it left out.
    // uv has one cutoff per name, so it must admit every fork we still ask for.
    // The graph gate judges each version uv actually chose.
    let mut targets = BTreeMap::new();
    for target in &plan.target_cutoffs {
        if plan.changes.iter().any(|change| {
            change.package == target.package && change.from == target.from && change.to == target.to
        }) {
            let cutoff = targets.entry(&target.package.name).or_insert(target.cutoff);
            *cutoff = match (*cutoff, target.cutoff) {
                (Some(a), Some(b)) => Some(a.max(b)),
                _ => None,
            };
        }
    }
    for (name, cutoff) in targets {
        // A redundant override can make uv 0.9 forget the locked preferences.
        let current = for_package(project, name);
        if current
            .as_deref()
            .and_then(|value| cutoff_at(value, plan.evaluated_at?))
            != cutoff
        {
            packages.insert(
                name.clone(),
                cutoff.map_or(PackageCutoff::Disabled, |instant| {
                    PackageCutoff::Cutoff(instant.to_string())
                }),
            );
        }
    }
    for name in undated {
        packages.insert(name.clone(), PackageCutoff::Disabled);
    }
    let mut args = Vec::new();
    if let Some(default) = &project.exclude_newer {
        args.extend(["--exclude-newer".into(), default.clone()]);
    }
    for (package, cutoff) in packages {
        args.extend([
            "--exclude-newer-package".into(),
            format!("{package}={}", cutoff.as_arg()),
        ]);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::{PackageCutoff, package_cutoffs};
    use cooldown_core::WindowSpec;
    use jiff::SignedDuration;
    use std::collections::{BTreeMap, BTreeSet};

    fn days(count: i64) -> WindowSpec {
        WindowSpec::MinAge(SignedDuration::from_hours(24 * count))
    }

    /// Each window kind maps to the uv value that keeps the recorded lock options stable: a
    /// relative span for an age, the instant for a freeze, and `false` for no window at all.
    #[test]
    fn windows_map_to_uv_package_cutoffs() -> Result<(), jiff::Error> {
        let freeze: jiff::Timestamp = "2026-10-01T00:00:00Z".parse()?;
        let windows = BTreeMap::from([
            ("onnxruntime".to_string(), days(0)),
            ("ruff".to_string(), WindowSpec::Latest),
            ("numpy".to_string(), days(30)),
            (
                "torch".to_string(),
                WindowSpec::MinAge(SignedDuration::from_hours(36)),
            ),
            ("pinned".to_string(), WindowSpec::Freeze(freeze)),
        ]);

        assert_eq!(
            package_cutoffs(&windows),
            BTreeMap::from([
                ("numpy".to_string(), PackageCutoff::Cutoff("30 days".into())),
                ("onnxruntime".to_string(), PackageCutoff::Disabled),
                (
                    "pinned".to_string(),
                    PackageCutoff::Cutoff("2026-10-01T00:00:00Z".into())
                ),
                ("ruff".to_string(), PackageCutoff::Disabled),
                (
                    "torch".to_string(),
                    PackageCutoff::Cutoff("36 hours".into())
                ),
            ])
        );
        Ok(())
    }

    /// Only names the gate can match against `uv.lock` are carried to uv.
    #[test]
    fn package_cutoffs_keep_only_normalized_python_names() {
        let windows: BTreeMap<String, WindowSpec> = [
            "types-pyyaml",
            "zope-interface2",
            "Foo_Bar",
            "foo_bar",
            "foo--bar",
            "-foo",
            "@scope/pkg",
            "github.com/acme/widget",
            "serde_json_merge",
        ]
        .into_iter()
        .map(|name| (name.to_string(), WindowSpec::Latest))
        .collect();

        let names: Vec<String> = package_cutoffs(&windows).into_keys().collect();
        assert_eq!(names, ["types-pyyaml", "zope-interface2"]);
    }

    #[test]
    fn trial_arguments_keep_relative_absolute_and_disabled_windows() {
        use crate::UV_ID;
        use cooldown_core::{Plan, Project};

        let mut project = Project::detected(".".into(), UV_ID, "pyproject.toml".into());
        project.exclude_newer = Some("14 days".into());
        project.exclude_newer_package = BTreeMap::from([
            ("ink".into(), days(30)),
            ("quill".into(), WindowSpec::Latest),
            (
                "paper".into(),
                WindowSpec::Freeze("2024-01-01T00:00:00Z".parse().unwrap()),
            ),
        ]);
        assert_eq!(
            super::args(
                &project,
                &Plan::default(),
                &BTreeSet::from(["stamp".into()])
            ),
            [
                "--exclude-newer",
                "14 days",
                "--exclude-newer-package",
                "ink=30 days",
                "--exclude-newer-package",
                "paper=2024-01-01T00:00:00Z",
                "--exclude-newer-package",
                "quill=false",
                "--exclude-newer-package",
                "stamp=false",
            ]
        );
        assert_eq!(
            super::for_package(&project, "ink").as_deref(),
            Some("30 days")
        );
        assert_eq!(super::for_package(&project, "quill"), None);
        assert_eq!(
            super::for_package(&project, "pen").as_deref(),
            Some("14 days")
        );
    }
}
