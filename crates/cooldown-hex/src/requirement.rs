//! Hex version requirements, as `mix.exs` and the requirements inside `mix.lock` spell them.
//!
//! A requirement is clauses joined by `or`, each comparisons joined by `and`, each an operator
//! (`==`, `>`, `>=`, `<`, `<=`, `~>`) or none, which means `==`, before a version. Hex's solver
//! admits every version the range covers, prereleases included, and only prefers stable ones, so
//! a prerelease is matched like any other version.

use semver::Version;
use std::cmp::Ordering;

/// A parsed Hex requirement.
#[derive(Debug)]
pub(crate) struct Requirement {
    /// The `or`-joined clauses, each holding `and`-joined comparisons.
    clauses: Vec<Vec<Comparison>>,
}

/// One comparison of a version against a bound.
#[derive(Debug)]
struct Comparison {
    op: Op,
    version: Version,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Eq,
    Gt,
    Ge,
    Lt,
    Le,
}

impl Requirement {
    /// Parses `text`, or returns `None` when it is not a Hex requirement cooldown can read.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let clauses = text
            .split(" or ")
            .map(|clause| {
                clause
                    .split(" and ")
                    .map(comparisons)
                    .collect::<Option<Vec<_>>>()
                    .map(|parts| parts.into_iter().flatten().collect())
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Requirement { clauses })
    }

    /// Whether `version` satisfies the requirement.
    pub(crate) fn matches(&self, version: &Version) -> bool {
        self.clauses.iter().any(|clause| {
            clause.iter().all(|Comparison { op, version: bound }| {
                let ordering = version.cmp_precedence(bound);
                match op {
                    Op::Eq => ordering == Ordering::Equal,
                    Op::Gt => ordering == Ordering::Greater,
                    Op::Ge => ordering != Ordering::Less,
                    Op::Lt => ordering == Ordering::Less,
                    Op::Le => ordering != Ordering::Greater,
                }
            })
        })
    }

    /// The one version the requirement admits, when it is a lone exact version.
    pub(crate) fn exact(&self) -> Option<&Version> {
        match self.clauses.as_slice() {
            [clause] => match clause.as_slice() {
                [
                    Comparison {
                        op: Op::Eq,
                        version,
                    },
                ] => Some(version),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether the requirement is one exact version, the `locked` one.
    pub(crate) fn pins(&self, locked: &Version) -> bool {
        self.exact()
            .is_some_and(|version| version.cmp_precedence(locked).is_eq())
    }
}

/// The comparisons one operator and version spell: one, or two for `~>`.
fn comparisons(text: &str) -> Option<Vec<Comparison>> {
    let text = text.trim();
    let (op, version) = [
        ("~>", None),
        (">=", Some(Op::Ge)),
        ("<=", Some(Op::Le)),
        ("==", Some(Op::Eq)),
        (">", Some(Op::Gt)),
        ("<", Some(Op::Lt)),
    ]
    .into_iter()
    .find_map(|(spelling, op)| Some((op, text.strip_prefix(spelling)?.trim())))
    .unwrap_or((Some(Op::Eq), text));
    let Some(op) = op else {
        return pessimistic(version);
    };
    Some(vec![Comparison {
        op,
        version: Version::parse(version).ok()?,
    }])
}

/// `~> version`: at least `version`, and below the next minor when it names a patch, else below
/// the next major, a prerelease of that next version excluded too.
fn pessimistic(version: &str) -> Option<Vec<Comparison>> {
    let (floor, ceiling) = match Version::parse(version) {
        Ok(floor) => {
            let ceiling = Version::parse(&format!("{}.{}.0-0", floor.major, floor.minor + 1));
            (floor, ceiling.ok()?)
        }
        // `~> 2.0` names no patch, which a full version needs before any prerelease or build.
        Err(_) => {
            let split = version.find(['-', '+']).unwrap_or(version.len());
            let (release, suffix) = version.split_at(split);
            let floor = Version::parse(&format!("{release}.0{suffix}")).ok()?;
            let ceiling = Version::parse(&format!("{}.0.0-0", floor.major + 1)).ok()?;
            (floor, ceiling)
        }
    };
    Some(vec![
        Comparison {
            op: Op::Ge,
            version: floor,
        },
        Comparison {
            op: Op::Lt,
            version: ceiling,
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::Requirement;
    use semver::Version;

    fn matches(requirement: &str, version: &str) -> bool {
        let requirement = Requirement::parse(requirement).expect("a requirement");
        requirement.matches(&Version::parse(version).expect("a version"))
    }

    /// `~>` with a patch stays in its minor, without one in its major, and a prerelease of the
    /// next line stays outside either, while an explicit `<` admits it.
    #[test]
    fn pessimistic_requirements_stay_inside_their_line() {
        assert!(matches("~> 1.1.0", "1.1.2"));
        assert!(!matches("~> 1.1.0", "1.2.0"));
        assert!(!matches("~> 1.1.0", "1.2.0-rc.1"));
        assert!(matches("~> 1.1.0", "1.1.3-rc.1"));
        assert!(matches("~> 2.0", "2.9.0"));
        assert!(!matches("~> 2.0", "3.0.0-rc.1"));
        assert!(!matches("~> 2.0.1-rc.1", "2.0.0"));
        assert!(matches("~> 2.0.1-rc.1", "2.0.1-rc.2"));
        assert!(matches("< 2.1.0", "2.1.0-rc.1"));
        assert!(matches("~> 2.0-rc.1", "2.0.0-rc.3"));
        assert!(!matches("~> 2.0-rc.1", "2.0.0-beta.1"));
    }

    /// `or` admits either clause, `and` needs both, and a bare version is exact.
    #[test]
    fn clauses_and_comparisons_combine() {
        assert!(matches("1.1.0 or 1.1.2", "1.1.2"));
        assert!(!matches("1.1.0 or 1.1.2", "1.1.1"));
        assert!(matches(">= 1.0.0 and < 2.0.0", "1.9.9"));
        assert!(!matches(">= 1.0.0 and < 2.0.0", "2.0.0"));
        assert!(matches(">= 1.1.2", "1.2.1"));
        assert!(!matches(">= 1.1.2", "1.1.1"));
        assert!(Requirement::parse("!= 1.0.0").is_none());
    }

    /// Only one exact version, the locked one, is a pin.
    #[test]
    fn only_a_lone_exact_version_pins() {
        let locked = Version::parse("1.1.2").expect("a version");
        for exact in ["1.1.2", "== 1.1.2", "==1.1.2"] {
            assert!(
                Requirement::parse(exact).expect("exact").pins(&locked),
                "{exact}"
            );
        }
        for other in ["1.1.0", "~> 1.1.2", "1.1.2 or 1.1.3", ">= 1.1.2"] {
            assert!(
                !Requirement::parse(other).expect("parsed").pins(&locked),
                "{other}"
            );
        }
    }
}
