//! How the packages of a conda lock compare: conda packages by conda's own rules, and PyPI packages
//! by Python's.
//!
//! Conda accepts versions that Python does not, such as `9e` of `jpeg` or `1.7_6` of `r-matrix`.
//! Its order comes from the library pixi uses, while what counts as a major step or a prerelease is
//! cooldown's reading of the text.

use crate::registry::CONDA;
use cooldown_adapter_util::{RegistryVersionClassifier, build_registry_releases};
use cooldown_core::{MajorKey, RawRelease, Release, ReleaseQuality, UpdateKind};
use cooldown_uv::version as pep440;
use rattler_conda_version::Version;

/// How the versions of a package from `registry` compare.
pub(crate) fn versions_of(registry: Option<&str>) -> RegistryVersionClassifier {
    if registry == Some(CONDA) {
        return RegistryVersionClassifier {
            is_valid: |version| parse(version).is_some(),
            compare: |left, right| parse(left).cmp(&parse(right)),
            major_key,
            major_number: |version| number_at(version, 0),
            classify_kind,
            classify_quality: |version| quality(components(version).any(marks_prerelease)),
        };
    }
    RegistryVersionClassifier {
        is_valid: |version| pep440::parse(version).is_some(),
        compare: pep440::compare,
        major_key: pep440::major_key,
        major_number: pep440::major_number,
        classify_kind: pep440::classify_kind,
        classify_quality: |version| quality(pep440::is_prerelease(version)),
    }
}

/// Builds the releases of the package locked at `current` from the `raw` ones `registry` lists.
pub(crate) fn build_releases(
    registry: Option<&str>,
    current: &str,
    raw: Vec<RawRelease>,
) -> Vec<Release> {
    // A last letter is a beta in `mvapich` 5.0.0b, and counts releases in `tzdata` 2025b.
    // A package that got as far as `d` counts them.
    let counts_by_letter = registry == Some(CONDA)
        && raw
            .iter()
            .filter_map(|release| last_letter(release.version.as_str()))
            .any(|letter| letter > 'c');
    let mut releases = build_registry_releases(current, raw, versions_of(registry));
    if counts_by_letter {
        for release in &mut releases {
            if last_letter(release.version.as_str()).is_some() {
                release.quality = ReleaseQuality::Stable;
            }
        }
    }
    releases
}

fn quality(prerelease: bool) -> ReleaseQuality {
    if prerelease {
        ReleaseQuality::Prerelease
    } else {
        ReleaseQuality::Stable
    }
}

fn parse(version: &str) -> Option<Version> {
    version.parse().ok()
}

/// The parts of `version` between dots and underscores, without its epoch and its local part.
fn components(version: &str) -> impl Iterator<Item = &str> {
    let version = version.split_once('!').map_or(version, |(_, rest)| rest);
    let version = version.split_once('+').map_or(version, |(rest, _)| rest);
    version.split(['.', '_'])
}

/// The first number in the component at `index`, as the 8 of `v8p5r1`.
fn number_at(version: &str, index: usize) -> Option<u64> {
    components(version)
        .nth(index)?
        .split(|c: char| !c.is_ascii_digit())
        .find(|digits| !digits.is_empty())?
        .parse()
        .ok()
}

/// The epoch and the first number, the same key [`pep440::major_key`] gives.
fn major_key(version: &str) -> MajorKey {
    let key = parse(version).zip(number_at(version, 0));
    MajorKey(key.map_or_else(String::new, |(version, major)| {
        format!("{}!{major}", version.epoch())
    }))
}

/// The kind of the step from `current` to `candidate`: by the first number that differs, as for
/// Python versions.
fn classify_kind(current: &str, candidate: &str) -> Option<UpdateKind> {
    parse(current).zip(parse(candidate))?;
    let minor = |version| number_at(version, 1).unwrap_or_default();
    Some(if major_key(current) != major_key(candidate) {
        UpdateKind::Major
    } else if minor(current) != minor(candidate) {
        UpdateKind::Minor
    } else {
        UpdateKind::Patch
    })
}

/// Whether `component` is a prerelease marker, with a number on either side or none.
///
/// Conda orders versions but does not say which are stable, so this goes by what projects write.
fn marks_prerelease(component: &str) -> bool {
    let marker = component
        .trim_matches(|c: char| c.is_ascii_digit())
        .to_ascii_lowercase();
    matches!(
        marker.as_str(),
        "a" | "b" | "c" | "alpha" | "beta" | "rc" | "pre" | "preview" | "dev"
    )
}

/// The single letter after the last number of `version`, as the `e` of `9e`.
fn last_letter(version: &str) -> Option<char> {
    let mut end = version.chars().rev();
    let letter = end.next().filter(char::is_ascii_lowercase)?;
    end.next()
        .is_some_and(|c| c.is_ascii_digit())
        .then_some(letter)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cooldown_uv::pypi::PYPI;
    use std::cmp::Ordering;

    /// Steps between versions that conda-forge packages have, and the kind of each.
    #[test]
    fn conda_versions_step_by_their_own_numbers() {
        let versions = versions_of(Some(CONDA));
        for (older, newer, kind) in [
            ("2025b", "2025c", UpdateKind::Patch),
            ("2025c", "2026a", UpdateKind::Major),
            ("1.1.1a", "1.1.1w", UpdateKind::Patch),
            ("9e", "10e", UpdateKind::Major),
            ("1.7_5", "1.7_6", UpdateKind::Patch),
            ("7.3_60", "7.3_60.0.1", UpdateKind::Patch),
            ("1.10.2", "1.11.1.git.kitware.jobserver", UpdateKind::Minor),
            ("1!161.3030", "1!164.3095", UpdateKind::Major),
            ("v0.7.0", "v1.0.0", UpdateKind::Major),
            ("v8p5r1", "v9.0.0", UpdateKind::Major),
            ("3.0", "3.1rc1", UpdateKind::Minor),
        ] {
            let order = (versions.compare)(older, newer);
            assert_eq!(order, Ordering::Less, "{older} {newer}");
            let step = (versions.classify_kind)(older, newer);
            assert_eq!(step, Some(kind), "{older} {newer}");
        }
        assert_eq!((versions.major_number)("v1.0.0"), Some(1));
        assert_eq!((versions.major_number)("1!164.3095"), Some(164));
    }

    fn listed(version: &str) -> RawRelease {
        RawRelease {
            version: cooldown_core::Version::new(version),
            published_at: None,
            yanked: false,
            artifacts: Vec::new(),
        }
    }

    /// The prereleases of a package from `registry` that has `versions`, in ascending order.
    fn prereleases(registry: &str, versions: &[&str]) -> Vec<String> {
        let raw = versions.iter().map(|version| listed(version)).collect();
        build_releases(Some(registry), "1.0", raw)
            .into_iter()
            .filter(|release| release.quality == ReleaseQuality::Prerelease)
            .map(|release| release.version.to_string())
            .collect()
    }

    /// `medcoupling` has builds of both spellings, and neither is an update of the other.
    #[test]
    fn two_spellings_of_a_version_are_no_step_apart() {
        for spellings in [["9_14_0", "9.14.0"], ["9.14.0", "9_14_0"]] {
            let raw = ["9.13.0", "9.15.0"].iter().chain(&spellings);
            let raw = raw.map(|version| listed(version)).collect();
            let orders: Vec<_> = build_releases(Some(CONDA), "9.14.0", raw)
                .into_iter()
                .map(|release| release.order)
                .collect();
            let [older, first, second, newer] = orders.as_slice() else {
                panic!("a release is missing: {orders:?}");
            };
            assert!(older < first && first == second && second < newer);
        }
    }

    /// A letter after the last number counts the releases of some packages, and marks a beta of
    /// others.
    #[test]
    fn a_last_letter_counts_releases_where_a_package_went_past_c() {
        let openssl = ["1.1.1a", "1.1.1b", "1.1.1w", "3.0.0", "3.0.0beta1"];
        assert_eq!(prereleases(CONDA, &openssl), ["3.0.0beta1"]);
        let tzdata = ["2025b", "2025c", "2026a", "2026e"];
        assert_eq!(prereleases(CONDA, &tzdata), [""; 0]);
        assert_eq!(prereleases(CONDA, &["4.1", "5.0.0b"]), ["5.0.0b"]);
        // On PyPI a letter is what Python says it is.
        assert_eq!(
            prereleases(PYPI, &["1.0", "1.1a", "1.1b"]),
            ["1.1a", "1.1b"]
        );
    }

    #[test]
    fn prerelease_markers_are_whole_components() {
        let marked = [
            "1.0a1",
            "1.1.0dev1",
            "1.1.b2",
            "2.0.beta",
            "2.6.0rc1",
            "3.0_alpha",
            "11.0.0a.0",
        ];
        assert_eq!(prereleases(CONDA, &marked), marked);
        let revisions = ["1.24.0.130_g21895fa6", "1.24.0.132_gc74611b1", "1.0.post1"];
        assert_eq!(prereleases(CONDA, &revisions), [""; 0]);
    }
}
