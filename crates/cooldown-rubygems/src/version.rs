//! `RubyGems` version semantics. Gem versions are dot-separated segments where any segment may be
//! numeric or a letter run (a letter run marks a prerelease, e.g. `1.0.0.beta1`). The cooldown core
//! treats versions opaquely; this module supplies the ordering, the update kind, and the
//! compatibility-major used to gate `--major`, implementing `RubyGems`' own comparison rules.

use cooldown_core::{MajorKey, UpdateKind};
use std::cmp::Ordering;

/// One comparison segment of a gem version: a numeric run or a letter run.
#[derive(PartialEq, Eq)]
enum Seg {
    Num(u64),
    Str(String),
}

/// Tokenises a gem version into comparison segments. Following `RubyGems`, `-` is treated like `.`,
/// and within a dot-part each maximal run of digits or non-digits becomes its own segment
/// (`beta1` → `beta`, `1`).
fn segments(v: &str) -> Vec<Seg> {
    let mut out = Vec::new();
    for part in v.replace('-', ".").split('.') {
        let mut run = String::new();
        let mut run_is_digit: Option<bool> = None;
        for c in part.chars() {
            let is_digit = c.is_ascii_digit();
            if run_is_digit == Some(is_digit) {
                run.push(c);
            } else {
                push_run(&mut out, &run, run_is_digit);
                run = c.to_string();
                run_is_digit = Some(is_digit);
            }
        }
        push_run(&mut out, &run, run_is_digit);
    }
    out
}

fn push_run(out: &mut Vec<Seg>, run: &str, is_digit: Option<bool>) {
    match is_digit {
        Some(true) => out.push(Seg::Num(run.parse().unwrap_or(0))),
        Some(false) if !run.is_empty() => out.push(Seg::Str(run.to_string())),
        _ => {}
    }
}

/// Tokenises a gem version into `RubyGems`' canonical comparison segments: [`segments`] with the
/// zeros that end its release part and its prerelease part dropped.
/// `RubyGems` compares these, so `1.8.0.rc2` and `1.8.rc2` are the same version.
fn canonical_segments(v: &str) -> Vec<Seg> {
    let mut release = segments(v);
    let prerelease_start = release
        .iter()
        .position(|segment| matches!(segment, Seg::Str(_)))
        .unwrap_or(release.len());
    let mut prerelease = release.split_off(prerelease_start);
    drop_trailing_zeros(&mut release);
    drop_trailing_zeros(&mut prerelease);
    release.append(&mut prerelease);
    release
}

fn drop_trailing_zeros(segments: &mut Vec<Seg>) {
    while segments.last() == Some(&Seg::Num(0)) {
        segments.pop();
    }
}

/// The numeric segments before the first letter run: `RubyGems`' release version, which drops a
/// prerelease's letters and everything after them (`1.9.0.rc1` → `1.9.0`).
fn release_numbers(v: &str) -> Vec<u64> {
    segments(v)
        .into_iter()
        .map_while(|segment| match segment {
            Seg::Num(number) => Some(number),
            Seg::Str(_) => None,
        })
        .collect()
}

fn join_numbers(numbers: &[u64]) -> String {
    numbers
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// Returns `RubyGems`' release version of `v` (`Gem::Version#release`): `v` itself for a release,
/// and the numbers before the first letter run for a prerelease (`1.9.0.rc1` → `1.9.0`).
pub(crate) fn release(v: &str) -> String {
    join_numbers(&release_numbers(v))
}

/// Returns `RubyGems`' bumped version of `v` (`Gem::Version#bump`), the exclusive ceiling of a
/// `~> v` requirement.
///
/// The release version's last segment is dropped unless it is the only one, and the new last
/// segment is incremented, so the bump keeps the requirement's precision: `1.8.0` → `1.9`,
/// `1.8` → `2`, `1` → `2`.
pub(crate) fn bump(v: &str) -> String {
    let mut numbers = release_numbers(v);
    if numbers.len() > 1 {
        numbers.pop();
    }
    if let Some(last) = numbers.last_mut() {
        *last = last.saturating_add(1);
    }
    join_numbers(&numbers)
}

/// Returns `true` when `v` is a prerelease — i.e. any segment is a letter run, per `RubyGems`.
///
/// # Examples
///
/// ```
/// use cooldown_rubygems::version::is_prerelease;
///
/// assert!(is_prerelease("1.0.0.beta1"));
/// assert!(!is_prerelease("1.0.0"));
/// ```
#[must_use]
pub fn is_prerelease(v: &str) -> bool {
    segments(v).iter().any(|s| matches!(s, Seg::Str(_)))
}

/// The first two numeric axes of a gem version.
struct MajorMinor {
    /// The first numeric segment (the major axis); `0` when absent.
    major: u64,
    /// The next numeric segment after the major (the minor axis); `0` when absent.
    minor: u64,
}

/// The first numeric segment (the major), and the next numeric segment after it (the minor).
fn major_minor(v: &str) -> MajorMinor {
    let nums: Vec<u64> = segments(v)
        .into_iter()
        .filter_map(|s| match s {
            Seg::Num(n) => Some(n),
            Seg::Str(_) => None,
        })
        .collect();
    MajorMinor {
        major: nums.first().copied().unwrap_or(0),
        minor: nums.get(1).copied().unwrap_or(0),
    }
}

/// Returns the compatibility "major" key for `v`, gating `--major`. As with SemVer/cargo, a `0.x`
/// gem treats its minor as the breaking axis, so `0.2 → 0.3` is a major jump.
///
/// # Examples
///
/// ```
/// use cooldown_rubygems::version::major_key;
/// use cooldown_core::MajorKey;
///
/// assert_eq!(major_key("1.2.3"), MajorKey("1".into()));
/// assert_eq!(major_key("0.2.0"), MajorKey("0.2".into()));
/// ```
#[must_use]
pub fn major_key(v: &str) -> MajorKey {
    let MajorMinor { major, minor } = major_minor(v);
    if major > 0 {
        MajorKey(major.to_string())
    } else {
        MajorKey(format!("0.{minor}"))
    }
}

/// Returns the first numeric version segment.
#[must_use]
pub fn major_number(v: &str) -> Option<u64> {
    segments(v).into_iter().find_map(|segment| match segment {
        Seg::Num(number) => Some(number),
        Seg::Str(_) => None,
    })
}

/// Classifies the [`UpdateKind`] of moving from `current` to `cand` by the first two numeric axes.
///
/// # Examples
///
/// ```
/// use cooldown_rubygems::version::classify_kind;
/// use cooldown_core::UpdateKind;
///
/// assert_eq!(classify_kind("1.2.3", "2.0.0"), Some(UpdateKind::Major));
/// assert_eq!(classify_kind("1.2.3", "1.2.4"), Some(UpdateKind::Patch));
/// ```
#[must_use]
pub fn classify_kind(current: &str, cand: &str) -> Option<UpdateKind> {
    let current = major_minor(current);
    let cand = major_minor(cand);
    if current.major != cand.major {
        Some(UpdateKind::Major)
    } else if current.minor != cand.minor {
        Some(UpdateKind::Minor)
    } else {
        Some(UpdateKind::Patch)
    }
}

/// Compares two gem versions per `RubyGems`' rules: canonical segment by segment, numeric runs
/// numerically, letter runs lexically, a numeric run outranking a letter run at the same position
/// (a release beats a prerelease), and a missing segment treated as numeric `0`.
///
/// The canonical segments drop the zeros that end the release part and the prerelease part, so
/// `1.8.rc3` is newer than `1.8.0.rc2`.
///
/// # Examples
///
/// ```
/// use cooldown_rubygems::version::compare;
/// use std::cmp::Ordering;
///
/// assert_eq!(compare("1.2.3", "1.2.4"), Ordering::Less);
/// // A release outranks its own prerelease.
/// assert_eq!(compare("1.0.0", "1.0.0.beta1"), Ordering::Greater);
/// ```
#[must_use]
pub fn compare(left: &str, right: &str) -> Ordering {
    let (lefts, rights) = (canonical_segments(left), canonical_segments(right));
    let zero = Seg::Num(0);
    for idx in 0..lefts.len().max(rights.len()) {
        let lhs = lefts.get(idx).unwrap_or(&zero);
        let rhs = rights.get(idx).unwrap_or(&zero);
        let ord = match (lhs, rhs) {
            (Seg::Num(ln), Seg::Num(rn)) => ln.cmp(rn),
            (Seg::Str(ls), Seg::Str(rs)) => ls.cmp(rs),
            (Seg::Num(_), Seg::Str(_)) => Ordering::Greater,
            (Seg::Str(_), Seg::Num(_)) => Ordering::Less,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering::*;

    #[test]
    fn ordering_and_prerelease() {
        assert_eq!(compare("1.2.3", "1.2.4"), Less);
        assert_eq!(compare("1.10.0", "1.9.0"), Greater); // numeric, not lexical
        assert_eq!(compare("1.0.0", "1.0.0.beta1"), Greater); // release beats prerelease
        assert_eq!(compare("1.0", "1.0.0"), Equal); // trailing zero padding
        assert_eq!(compare("1.0.0.rc1", "1.0.0.rc2"), Less);
        // A zero before the prerelease letters is not a segment of its own.
        assert_eq!(compare("1.8.rc3", "1.8.0.rc2"), Greater);
        assert_eq!(compare("1.8.0.rc2", "1.8.rc2"), Equal);
        assert_eq!(compare("1.9.0.rc1", "1.9"), Less);
        assert!(is_prerelease("5.0.0.rc1"));
        assert!(!is_prerelease("5.0.0"));
    }

    #[test]
    fn keys_and_kinds() {
        assert_eq!(major_key("1.2.3"), MajorKey("1".into()));
        assert_eq!(major_key("0.2.7"), MajorKey("0.2".into()));
        assert_eq!(classify_kind("1.2.3", "2.0.0"), Some(UpdateKind::Major));
        assert_eq!(classify_kind("1.2.3", "1.3.0"), Some(UpdateKind::Minor));
        assert_eq!(classify_kind("1.2.3", "1.2.4"), Some(UpdateKind::Patch));
    }

    #[test]
    fn release_and_bump_follow_rubygems() {
        assert_eq!(release("1.9.0.rc1"), "1.9.0");
        assert_eq!(release("1.8.9"), "1.8.9");
        assert_eq!(bump("1.8.0"), "1.9");
        assert_eq!(bump("1.8"), "2");
        assert_eq!(bump("1"), "2");
        // A prerelease bumps from its release version.
        assert_eq!(bump("1.0.0.beta"), "1.1");
    }
}
