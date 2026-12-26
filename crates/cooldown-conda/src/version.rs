//! How the packages of a conda lock compare: conda packages by conda's own rules, and PyPI packages
//! by Python's.
//!
//! Conda accepts versions that Python does not, such as `9e` of `jpeg` or `1.7_6` of `r-matrix`.
//! Their parts and their order come from the library pixi uses.
//! What counts as a major step or a prerelease is cooldown's reading of those parts.

use crate::registry::CONDA;
use cooldown_adapter_util::{RegistryVersionClassifier, build_registry_releases};
use cooldown_core::{MajorKey, RawRelease, Release, ReleaseQuality, UpdateKind};
use cooldown_uv::version as pep440;
use rattler_conda_version::version::{Component, SegmentIter, Version};

/// How the versions of a package from `registry` compare.
pub(crate) fn versions_of(registry: Option<&str>) -> RegistryVersionClassifier {
    if registry == Some(CONDA) {
        return RegistryVersionClassifier {
            is_valid: |version| parse(version).is_some(),
            compare: |left, right| parse(left).cmp(&parse(right)),
            major_key,
            major_number: |version| number_at(&parse(version)?, 0),
            classify_kind,
            classify_quality: |version| {
                quality(parse(version).is_some_and(|v| v.segments().any(|s| marks_prerelease(&s))))
            },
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
    let mut versions = versions_of(registry);
    // A letter after a number is a beta in `mvapich` 5.0.0b, and counts releases in `tzdata` 2025b.
    // The version does not tell, so this takes a package that got past `c` for one that counts.
    let counts_by_letter = |release: &RawRelease| {
        parse(release.version.as_str())
            .is_some_and(|version| version.segments().any(|s| letter(&s) > Some('c')))
    };
    if registry == Some(CONDA) && raw.iter().any(counts_by_letter) {
        versions.classify_quality = |version| {
            quality(parse(version).is_some_and(|version| {
                version
                    .segments()
                    .any(|s| marks_prerelease(&s) && letter(&s).is_none())
            }))
        };
    }
    build_registry_releases(current, raw, versions)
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

/// The first number written in the segment at `index`, as the 8 of `v8p5r1`.
fn number_at(version: &Version, index: usize) -> Option<u64> {
    let segment = version.segments().nth(index)?;
    // Conda puts a zero before a letter to compare the two.
    let written = usize::from(segment.has_implicit_default());
    segment
        .components()
        .skip(written)
        .find_map(Component::as_number)
}

/// The epoch and the first number, the same key [`pep440::major_key`] gives.
fn major_key(version: &str) -> MajorKey {
    let key = parse(version).and_then(|version| {
        let major = number_at(&version, 0)?;
        Some(format!("{}!{major}", version.epoch()))
    });
    MajorKey(key.unwrap_or_default())
}

/// The kind of the step from `current` to `candidate`: by the first number that differs, as for
/// Python versions.
fn classify_kind(current: &str, candidate: &str) -> Option<UpdateKind> {
    let (from, to) = (parse(current)?, parse(candidate)?);
    let differs = |index| {
        let number = |version| number_at(version, index).unwrap_or_default();
        number(&from) != number(&to)
    };
    Some(if from.epoch() != to.epoch() || differs(0) {
        UpdateKind::Major
    } else if differs(1) {
        UpdateKind::Minor
    } else {
        UpdateKind::Patch
    })
}

/// Whether `segment` has a prerelease marker, and beside it nothing but numbers.
///
/// Conda orders versions but does not say which are stable, so this goes by what projects write.
/// More text makes it something else, such as a git revision or the `8a_` of `tmux` 3.8a_, which
/// conda orders after 3.8_.
fn marks_prerelease(segment: &SegmentIter<'_>) -> bool {
    let mut texts = segment.components().filter(|part| !part.is_numeric());
    let marker = match texts.next() {
        Some(Component::Dev) => true,
        Some(Component::Iden(text)) => matches!(
            text.as_ref(),
            "a" | "b" | "c" | "alpha" | "beta" | "rc" | "pre" | "preview"
        ),
        _ => false,
    };
    marker && texts.next().is_none()
}

/// The letter of a `segment` that is a number and one letter, as the `e` of `9e`.
fn letter(segment: &SegmentIter<'_>) -> Option<char> {
    let mut parts = segment.components();
    let (number, text) = (parts.next()?, parts.next()?.as_iden()?);
    let mut letters = text.chars();
    let letter = letters.next()?;
    let alone = number.is_numeric() && letters.next().is_none() && parts.next().is_none();
    alone.then_some(letter)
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
        // `tmux` spells its patch releases so that conda orders them after the release.
        let tmux = ["3.7_", "3.7b_", "3.7c_", "3.8_", "3.8a_"];
        assert_eq!(prereleases(CONDA, &tmux), [""; 0]);
        // The letters of a git revision count nothing.
        let revisions = ["1.0_8e9025e", "1.0_b760e9e", "2.0b"];
        assert_eq!(prereleases(CONDA, &revisions), ["2.0b"]);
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
            "2.6.0RC1",
            "3.0_alpha",
            "11.0.0a.0",
        ];
        assert_eq!(prereleases(CONDA, &marked), marked);
        let revisions = ["1.24.0.130_g21895fa6", "1.24.0.132_gc74611b1", "1.0.post1"];
        assert_eq!(prereleases(CONDA, &revisions), [""; 0]);
    }
}
