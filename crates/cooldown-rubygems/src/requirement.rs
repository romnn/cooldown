//! `RubyGems` requirements as a `Gemfile.lock` records them: a conjunction of `op version`
//! constraints such as `~> 1.8.0, != 1.8.9`, matched with `Gem::Requirement`'s semantics.

use crate::version;
use std::cmp::Ordering;

/// A comparison operator of one plain constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

/// The plain operator spellings, two-character ones first so `>=` is never read as `>`.
const OPS: [(&str, Op); 6] = [
    ("!=", Op::Ne),
    (">=", Op::Ge),
    ("<=", Op::Le),
    ("=", Op::Eq),
    (">", Op::Gt),
    ("<", Op::Lt),
];

/// One constraint of a requirement.
#[derive(Debug, PartialEq)]
enum Constraint {
    /// `op version`.
    Compare { op: Op, version: String },
    /// `~> floor`: at least `floor`, with a release version below `ceiling`, the
    /// [`version::bump`] of `floor`.
    Pessimistic { floor: String, ceiling: String },
}

impl Constraint {
    /// Parses one `[op] version` constraint, `None` when its version does not start with a digit.
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let is_version = |version: &str| version.starts_with(|c: char| c.is_ascii_digit());
        if let Some(floor) = text.strip_prefix("~>").map(str::trim) {
            return is_version(floor).then(|| Constraint::Pessimistic {
                floor: floor.to_string(),
                ceiling: version::bump(floor),
            });
        }
        // A constraint without an operator means `=`, as in `RubyGems`.
        let (op, version) = OPS
            .iter()
            .find_map(|&(spelling, op)| text.strip_prefix(spelling).map(|rest| (op, rest.trim())))
            .unwrap_or((Op::Eq, text));
        is_version(version).then(|| Constraint::Compare {
            op,
            version: version.to_string(),
        })
    }

    fn matches(&self, candidate: &str) -> bool {
        match self {
            Constraint::Compare { op, version } => {
                let ordering = version::compare(candidate, version);
                match op {
                    Op::Eq => ordering == Ordering::Equal,
                    Op::Ne => ordering != Ordering::Equal,
                    Op::Gt => ordering == Ordering::Greater,
                    Op::Ge => ordering != Ordering::Less,
                    Op::Lt => ordering == Ordering::Less,
                    Op::Le => ordering != Ordering::Greater,
                }
            }
            // The ceiling is checked against the candidate's release version, so `~> 1.8.0`
            // rejects `1.9.0.rc1` although a literal `< 1.9` admits it.
            Constraint::Pessimistic { floor, ceiling } => {
                version::compare(candidate, floor) != Ordering::Less
                    && version::compare(&version::release(candidate), ceiling) == Ordering::Less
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
            .map(Constraint::parse)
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
            matches!(constraint, Constraint::Compare { op: Op::Eq, version }
                if version::compare(locked, version).is_eq())
        })
    }

    /// Whether a constraint caps the version from above: `~>`, `<` or `<=`.
    pub fn has_upper_bound(&self) -> bool {
        self.constraints.iter().any(|constraint| {
            matches!(
                constraint,
                Constraint::Pessimistic { .. }
                    | Constraint::Compare {
                        op: Op::Lt | Op::Le,
                        ..
                    }
            )
        })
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
