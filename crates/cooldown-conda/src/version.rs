//! How the packages of a conda lock compare: conda packages by conda's own rules, and PyPI packages
//! by Python's.
//!
//! Conda accepts versions that Python does not, such as `9e` of `jpeg` or `1.7_6` of `r-matrix`.
//! Their parts and their order come from the library pixi uses.
//! What counts as a major step or a prerelease is cooldown's reading of those parts.

use crate::registry::CONDA;
use cooldown_adapter_util::RegistryVersionClassifier;
use cooldown_core::{MajorKey, ReleaseQuality, UpdateKind};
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

/// Whether `segment` is a prerelease marker, which may have a number on either side.
///
/// Conda orders versions but does not say which are stable, so this goes by what projects write.
/// An `a`, `b` or `c` marks one only before a number.
/// At the end it often counts releases, as in `tzdata` 2025b or `tmux` 3.8a_, or belongs to a git
/// revision, and nothing in the version tells it from the beta that `mvapich` 5.0.0b is.
fn marks_prerelease(segment: &SegmentIter<'_>) -> bool {
    let mut parts = segment.components().skip_while(|part| part.is_numeric());
    let (marker, number) = (parts.next(), parts.next());
    let numbers_only = number.is_none_or(Component::is_numeric) && parts.next().is_none();
    let marks = match marker {
        Some(Component::Dev) => true,
        Some(Component::Iden(text)) => match text.as_ref() {
            "alpha" | "beta" | "rc" | "pre" | "preview" => true,
            "a" | "b" | "c" => number.is_some(),
            _ => false,
        },
        _ => false,
    };
    marks && numbers_only
}

#[cfg(test)]
mod tests {
    use super::*;
    use cooldown_adapter_util::build_registry_releases;
    use cooldown_core::RawRelease;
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

    /// `medcoupling` has builds of both spellings, and neither is an update of the other.
    #[test]
    fn two_spellings_of_a_version_are_no_step_apart() {
        for spellings in [["9_14_0", "9.14.0"], ["9.14.0", "9_14_0"]] {
            let raw = ["9.13.0", "9.15.0"].iter().chain(&spellings);
            let raw = raw.map(|version| RawRelease {
                version: cooldown_core::Version::new(*version),
                published_at: None,
                yanked: false,
                artifacts: Vec::new(),
            });
            let versions = versions_of(Some(CONDA));
            let orders: Vec<_> = build_registry_releases("9.14.0", raw.collect(), versions)
                .into_iter()
                .map(|release| release.order)
                .collect();
            let [older, first, second, newer] = orders.as_slice() else {
                panic!("a release is missing: {orders:?}");
            };
            assert!(older < first && first == second && second < newer);
        }
    }

    /// The quality of each of these is that of the version alone, whatever else the package has.
    #[test]
    fn a_prerelease_has_a_word_or_a_numbered_letter() {
        let is_prerelease = |registry, version: &str| {
            (versions_of(Some(registry)).classify_quality)(version) == ReleaseQuality::Prerelease
        };
        for version in [
            "21.12b0",
            "1.0a1",
            "1.1.b2",
            "1.1.0dev1",
            "1.53.0.dev20210324",
            "2.0.beta",
            "2.6.0RC1",
            "3.0_alpha",
            "11.0.0rc.1",
        ] {
            assert!(is_prerelease(CONDA, version), "{version}");
        }
        for version in [
            "2025b",
            "1.1.1a",
            "9c",
            "3.7_",
            "3.8a_",
            "0.0.0.2026.5.7.673658b",
            "1.24.0.130_g21895fa6",
            "1.24.0.132_gc74611b1",
            "1.0.post1",
            // These betas are spelled as the stable releases with a letter above.
            "5.0.0b",
            "11.0.0b.0",
        ] {
            assert!((versions_of(Some(CONDA)).is_valid)(version), "{version}");
            assert!(!is_prerelease(CONDA, version), "{version}");
        }
        // On PyPI a letter is what Python says it is.
        assert!(is_prerelease(PYPI, "1.1b"));
    }
}
