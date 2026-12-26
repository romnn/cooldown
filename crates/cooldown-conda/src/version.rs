//! The versions of conda packages, ordered by conda's own rules.
//!
//! Conda accepts versions that Python does not, such as `9e` of `jpeg` or `1.7_6` of an R package.
//! It also reads the letter of `tzdata` 2025b as part of the version, where Python reads a beta.

use crate::registry::CONDA;
use cooldown_adapter_util::RegistryVersionClassifier;
use cooldown_core::{MajorKey, ReleaseQuality, UpdateKind};
use cooldown_uv::version as pep440;
use std::cmp::Ordering;

/// How the versions of `registry` compare: by conda's rules on conda channels, and by Python's on
/// the package indexes the same locks name.
pub(crate) fn versions_of(registry: Option<&str>) -> RegistryVersionClassifier {
    if registry == Some(CONDA) {
        return RegistryVersionClassifier {
            is_valid: |version| CondaVersion::parse(version).is_some(),
            compare,
            major_key,
            major_number: |version| Some(CondaVersion::parse(version)?.segment(0)),
            classify_kind,
            classify_quality,
        };
    }
    RegistryVersionClassifier {
        is_valid: |version| pep440::parse(version).is_some(),
        compare: pep440::compare,
        major_key: pep440::major_key,
        major_number: pep440::major_number,
        classify_kind: pep440::classify_kind,
        classify_quality: |version| {
            if pep440::is_prerelease(version) {
                ReleaseQuality::Prerelease
            } else {
                ReleaseQuality::Stable
            }
        },
    }
}

/// A version as conda's [`VersionOrder`] reads it.
///
/// [`VersionOrder`]: https://docs.conda.io/projects/conda/en/stable/user-guide/concepts/pkg-specs.html#version-ordering
struct CondaVersion {
    epoch: u64,
    /// The components between dots and underscores.
    components: Vec<Component>,
    /// Those of the local version after a `+`.
    local: Vec<Component>,
}

/// A component's runs of digits and of other characters, starting with a number.
type Component = Vec<Run>;

/// A run of characters, in the order conda compares them: text, numbers, then `post`.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Run {
    Text(String),
    Number(u64),
    Post,
}

/// How conda spells `dev`, so that it comes before all other text.
const DEV: &str = "DEV";

/// What a missing run counts as, so that `1.1` equals `1.1.0`.
static ZERO: Run = Run::Number(0);

impl CondaVersion {
    fn parse(version: &str) -> Option<Self> {
        let mut version = version.trim().to_lowercase();
        if !version.contains('_') {
            version = version.replace('-', "_");
        }
        let (epoch, version) = match version.split_once('!') {
            Some((epoch, version)) => (epoch.parse().ok()?, version),
            None => (0, version.as_str()),
        };
        let (version, local) = match version.split_once('+') {
            Some((version, local)) => (version, components(local)?),
            None => (version, Vec::new()),
        };
        Some(CondaVersion {
            epoch,
            components: components(version)?,
            local,
        })
    }

    /// The number the component at `index` starts with, zero where there is none.
    fn segment(&self, index: usize) -> u64 {
        match self.components.get(index).and_then(|runs| runs.first()) {
            Some(Run::Number(number)) => *number,
            _ => 0,
        }
    }
}

/// The components of `version`, or `None` when one is empty or holds a character conda refuses.
///
/// An underscore at the end belongs to the last component: packages such as `openssl` add one to
/// sort `1.0.1_` before `1.0.1a`.
fn components(version: &str) -> Option<Vec<Component>> {
    let (version, tail) = match version.strip_suffix('_') {
        Some(version) => (version, "_"),
        None => (version, ""),
    };
    let mut names: Vec<String> = version.split(['.', '_']).map(ToOwned::to_owned).collect();
    names.last_mut()?.push_str(tail);
    names.iter().map(|name| component(name)).collect()
}

fn component(name: &str) -> Option<Component> {
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '*' | '_');
    if name.is_empty() || !name.chars().all(allowed) {
        return None;
    }
    let class = |c: char| (c.is_ascii_digit(), c == '*');
    let mut runs = Vec::new();
    if !name.starts_with(|c: char| c.is_ascii_digit()) {
        runs.push(Run::Number(0));
    }
    let mut rest = name;
    while let Some(first) = rest.chars().next() {
        let end = rest
            .find(|c| class(c) != class(first))
            .unwrap_or(rest.len());
        let (run, after) = rest.split_at(end);
        runs.push(match run {
            "post" => Run::Post,
            "dev" => Run::Text(DEV.to_owned()),
            _ if first.is_ascii_digit() => Run::Number(run.parse().ok()?),
            _ => Run::Text(run.to_owned()),
        });
        rest = after;
    }
    Some(runs)
}

/// Compares `left` with `right` as conda does, a version it refuses first.
pub(crate) fn compare(left: &str, right: &str) -> Ordering {
    match (CondaVersion::parse(left), CondaVersion::parse(right)) {
        (Some(left), Some(right)) => left
            .epoch
            .cmp(&right.epoch)
            .then_with(|| compare_components(&left.components, &right.components))
            .then_with(|| compare_components(&left.local, &right.local)),
        (left, right) => left.is_some().cmp(&right.is_some()),
    }
}

fn compare_components(left: &[Component], right: &[Component]) -> Ordering {
    for index in 0..left.len().max(right.len()) {
        let left = left.get(index).map_or(&[][..], Vec::as_slice);
        let right = right.get(index).map_or(&[][..], Vec::as_slice);
        for position in 0..left.len().max(right.len()) {
            let left = left.get(position).unwrap_or(&ZERO);
            let order = left.cmp(right.get(position).unwrap_or(&ZERO));
            if order.is_ne() {
                return order;
            }
        }
    }
    Ordering::Equal
}

/// The epoch and the first number, the same key [`pep440::major_key`] gives.
fn major_key(version: &str) -> MajorKey {
    let key = CondaVersion::parse(version)
        .map(|version| format!("{}!{}", version.epoch, version.segment(0)));
    MajorKey(key.unwrap_or_default())
}

/// The kind of the step from `current` to `candidate`: by the first number that differs, as for
/// Python versions.
pub(crate) fn classify_kind(current: &str, candidate: &str) -> Option<UpdateKind> {
    let current = CondaVersion::parse(current)?;
    let candidate = CondaVersion::parse(candidate)?;
    Some(
        if (current.epoch, current.segment(0)) != (candidate.epoch, candidate.segment(0)) {
            UpdateKind::Major
        } else if current.segment(1) != candidate.segment(1) {
            UpdateKind::Minor
        } else {
            UpdateKind::Patch
        },
    )
}

/// Conda has no prereleases of its own, so this goes by the words projects mark them with.
///
/// A single letter marks one only before a number, as in `1.0b2`: in `openssl` 1.1.1a or `tzdata`
/// 2025b it counts releases.
fn classify_quality(version: &str) -> ReleaseQuality {
    let marks = |runs: &Component| {
        runs.iter().enumerate().any(|(position, run)| match run {
            Run::Text(text) => match text.as_str() {
                DEV | "alpha" | "beta" | "rc" | "pre" | "preview" => true,
                "a" | "b" | "c" => matches!(runs.get(position + 1), Some(Run::Number(_))),
                _ => false,
            },
            Run::Number(_) | Run::Post => false,
        })
    };
    let marked =
        CondaVersion::parse(version).is_some_and(|version| version.components.iter().any(marks));
    if marked {
        ReleaseQuality::Prerelease
    } else {
        ReleaseQuality::Stable
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The order conda documents for its `VersionOrder`.
    #[test]
    fn versions_sort_as_conda_documents() {
        let groups: &[&[&str]] = &[
            &["0.4", "0.4.0"],
            &["0.4.1.rc", "0.4.1.RC"],
            &["0.4.1"],
            &["0.5a1"],
            &["0.5b3"],
            &["0.5C1"],
            &["0.5"],
            &["0.9.6"],
            &["0.960923"],
            &["1.0"],
            &["1.1dev1"],
            &["1.1_"],
            &["1.1a1"],
            &["1.1.0dev1", "1.1.dev1"],
            &["1.1.a1"],
            &["1.1.0rc1"],
            &["1.1.0", "1.1"],
            &["1.1.0post1", "1.1.post1"],
            &["1.1post1"],
            &["1996.07.12"],
            &["1!0.4.1"],
            &["1!3.1.1.6"],
            &["2!0.4.1"],
        ];
        let ranked: Vec<(usize, &str)> = groups
            .iter()
            .enumerate()
            .flat_map(|(rank, group)| group.iter().map(move |version| (rank, *version)))
            .collect();
        for (left_rank, left) in &ranked {
            for (right_rank, right) in &ranked {
                assert_eq!(
                    compare(left, right),
                    left_rank.cmp(right_rank),
                    "{left} and {right}"
                );
            }
        }
    }

    /// Versions of conda-forge packages that Python refuses or reads as a prerelease.
    #[test]
    fn the_versions_of_conda_packages_count_as_releases() {
        for (older, newer, kind) in [
            ("2025b", "2025c", UpdateKind::Patch),
            ("2025c", "2026a", UpdateKind::Major),
            ("1.1.1a", "1.1.1w", UpdateKind::Patch),
            ("9e", "10e", UpdateKind::Major),
            ("1.7_5", "1.7_6", UpdateKind::Patch),
            ("7.3-60", "7.3_60.0.1", UpdateKind::Patch),
            ("1.10.2", "1.11.1.git.kitware.jobserver", UpdateKind::Minor),
            ("1!161.3030", "1!164.3095", UpdateKind::Major),
        ] {
            assert_eq!(compare(older, newer), Ordering::Less, "{older} {newer}");
            assert_eq!(classify_kind(older, newer), Some(kind), "{older} {newer}");
            for version in [older, newer] {
                assert_eq!(
                    classify_quality(version),
                    ReleaseQuality::Stable,
                    "{version}"
                );
            }
        }
        for prerelease in [
            "1.0a1",
            "1.0b2",
            "2.6.0rc1",
            "2.0.beta",
            "1.1.0dev1",
            "3.0-alpha",
        ] {
            let quality = classify_quality(prerelease);
            assert_eq!(quality, ReleaseQuality::Prerelease, "{prerelease}");
        }
    }

    #[test]
    fn a_version_conda_refuses_is_none() {
        for version in [
            "", "1..2", "1.2 beta", "a!1.0", "1!2!3", "+1", "1.0+", "1-2_3", "1.0+a+b",
        ] {
            assert!(CondaVersion::parse(version).is_none(), "{version}");
        }
    }

    /// A lock mixes both, and `2025b` is a release on one and a beta on the other.
    #[test]
    fn each_registry_reads_its_own_versions() {
        let quality = |registry| (versions_of(registry).classify_quality)("2025b");
        assert_eq!(quality(Some(CONDA)), ReleaseQuality::Stable);
        assert_eq!(quality(Some("pypi")), ReleaseQuality::Prerelease);
    }
}
