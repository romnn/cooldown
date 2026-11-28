//! `RubyGems` requirements as a `Gemfile.lock` records them: a conjunction of `op version`
//! constraints such as `~> 1.8.0, != 1.8.9`, matched with `Gem::Requirement`'s semantics.

use crate::version;
use std::cmp::Ordering;

/// A comparison operator of one constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    /// `~>`: at least the version, and a release version below its [`version::bump`].
    Pessimistic,
}

/// The operator spellings, two-character ones first so `>=` is never read as `>`.
const OPS: [(&str, Op); 7] = [
    ("~>", Op::Pessimistic),
    ("!=", Op::Ne),
    (">=", Op::Ge),
    ("<=", Op::Le),
    ("=", Op::Eq),
    (">", Op::Gt),
    ("<", Op::Lt),
];

/// One `op version` constraint of a requirement.
#[derive(Debug, PartialEq)]
struct Constraint {
    op: Op,
    version: String,
}

impl Constraint {
    fn matches(&self, candidate: &str) -> bool {
        let ordering = version::compare(candidate, &self.version);
        match self.op {
            Op::Eq => ordering == Ordering::Equal,
            Op::Ne => ordering != Ordering::Equal,
            Op::Gt => ordering == Ordering::Greater,
            Op::Ge => ordering != Ordering::Less,
            Op::Lt => ordering == Ordering::Less,
            Op::Le => ordering != Ordering::Greater,
            // The ceiling is checked against the candidate's release version, so `~> 1.8.0`
            // rejects `1.9.0.rc1` although a literal `< 1.9` admits it.
            Op::Pessimistic => {
                ordering != Ordering::Less
                    && version::compare(&version::release(candidate), &version::bump(&self.version))
                        == Ordering::Less
            }
        }
    }
}

/// A parsed `RubyGems` requirement, which a version satisfies when it satisfies every constraint.
#[derive(Debug, PartialEq)]
pub struct Requirement {
    constraints: Vec<Constraint>,
}

impl Requirement {
    /// Parses a comma-separated requirement such as `>= 1.0, < 2`.
    ///
    /// A constraint without an operator means `=`, as in `RubyGems`.
    /// Returns `None` when a constraint's version does not start with a digit.
    pub fn parse(text: &str) -> Option<Self> {
        let constraints = text
            .split(',')
            .map(|constraint| {
                let constraint = constraint.trim();
                let (op, version) = OPS
                    .iter()
                    .find_map(|&(spelling, op)| {
                        constraint
                            .strip_prefix(spelling)
                            .map(|version| (op, version.trim()))
                    })
                    .unwrap_or((Op::Eq, constraint));
                version
                    .starts_with(|c: char| c.is_ascii_digit())
                    .then(|| Constraint {
                        op,
                        version: version.to_string(),
                    })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Requirement { constraints })
    }

    /// Whether `candidate` satisfies every constraint.
    pub fn matches(&self, candidate: &str) -> bool {
        self.constraints
            .iter()
            .all(|constraint| constraint.matches(candidate))
    }

    /// Whether an explicit `= X` constraint pins the requirement to exactly `locked`.
    pub fn pins(&self, locked: &str) -> bool {
        self.constraints.iter().any(|constraint| {
            constraint.op == Op::Eq && version::compare(locked, &constraint.version).is_eq()
        })
    }

    /// Whether a constraint caps the version from above: `~>`, `<` or `<=`.
    pub fn has_upper_bound(&self) -> bool {
        self.constraints
            .iter()
            .any(|constraint| matches!(constraint.op, Op::Pessimistic | Op::Lt | Op::Le))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requirement(text: &str) -> Requirement {
        Requirement::parse(text).unwrap_or_else(|| panic!("{text} parses"))
    }

    #[test]
    fn pessimistic_caps_the_release_version_at_the_bump() {
        let patch_line = requirement("~> 1.8.0");
        assert!(patch_line.matches("1.8.0"));
        assert!(patch_line.matches("1.8.9"));
        assert!(!patch_line.matches("1.9.0"));
        assert!(!patch_line.matches("1.14.5"));
        assert!(!patch_line.matches("1.7.9"));
        // The ceiling compares the release version, so a prerelease of the bump is excluded, while
        // one inside the line is admitted.
        assert!(!patch_line.matches("1.9.0.rc1"));
        assert!(patch_line.matches("1.8.9.rc1"));

        // Two segments allow any minor of the major.
        let minor_line = requirement("~> 1.8");
        assert!(minor_line.matches("1.14.5"));
        assert!(!minor_line.matches("2.0.0"));
    }

    #[test]
    fn a_literal_upper_bound_admits_a_prerelease_of_it() {
        // `1.9.0.rc1 < 1.9` holds in `RubyGems`, unlike under `~> 1.8.0`.
        assert!(requirement("< 1.9").matches("1.9.0.rc1"));
        assert!(!requirement("< 1.9").matches("1.9"));
        assert!(requirement("<= 1.9").matches("1.9.0"));
    }

    #[test]
    fn every_constraint_of_a_conjunction_holds() {
        let bounded = requirement("~> 1.8.0, != 1.8.9");
        assert!(bounded.matches("1.8.5"));
        assert!(!bounded.matches("1.8.9"));
        assert!(!bounded.matches("1.9.0"));

        let range = requirement(">= 1.0, < 2");
        assert!(range.matches("1.0"));
        assert!(range.matches("1.99"));
        assert!(!range.matches("0.9"));
        assert!(!range.matches("2.0.0"));
        assert!(requirement("> 1.0").matches("1.0.1"));
        assert!(!requirement("> 1.0").matches("1.0.0"));
    }

    #[test]
    fn an_exact_constraint_pins_only_its_own_version() {
        // A bare version means `=`.
        assert_eq!(requirement("1.2.3"), requirement("= 1.2.3"));
        assert!(requirement("= 1.2.3").pins("1.2.3"));
        assert!(requirement("= 1.2").pins("1.2.0"));
        assert!(!requirement("= 1.2.3").pins("1.2.4"));
        assert!(!requirement(">= 1.2.3").pins("1.2.3"));
        assert!(!requirement("!= 1.2.3").pins("1.2.3"));
    }

    #[test]
    fn only_a_ceiling_operator_is_an_upper_bound() {
        assert!(requirement("~> 1.8.0").has_upper_bound());
        assert!(requirement(">= 1.0, < 2").has_upper_bound());
        assert!(requirement("<= 2").has_upper_bound());
        assert!(!requirement(">= 0").has_upper_bound());
        assert!(!requirement("!= 1.8.9").has_upper_bound());
        assert!(!requirement("= 1.2.3").has_upper_bound());
    }

    #[test]
    fn a_constraint_without_a_version_does_not_parse() {
        assert_eq!(Requirement::parse("~>"), None);
        assert_eq!(Requirement::parse(">= 1, < x"), None);
        assert_eq!(Requirement::parse(""), None);
    }
}
