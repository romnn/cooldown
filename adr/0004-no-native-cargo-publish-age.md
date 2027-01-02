# 4. cooldown's own Cargo commands run without Cargo's `min-publish-age`

**Status:** accepted · **Date:** 2026-11-29

## Context

Cargo 1.100 stabilized native publish-age settings: `registries.<name>.min-publish-age`,
`registry.global-min-publish-age`, and `resolver.incompatible-publish-age`. A project that sets
them states a cooldown policy of its own, which cooldown should honor. Cargo enforces that age as
a hard resolver cutoff: a release younger than the age is unavailable to the resolver.

cooldown's Cargo executor lands an upgrade in steps. A step can move a crate whose current,
too-young version is exempt for now, and the exemption holds only while that version stays in the
lock. Under a hard cutoff, a version that leaves the lock in one step can never be resolved back in
a later step, so a correct stepwise plan can become unresolvable halfway.

## Decision

**cooldown imports Cargo's crates.io publish age as a native policy layer** and evaluates it in its
own evaluator with every other policy. It outranks cooldown's built-in default window,
and cooldown metadata in `Cargo.toml`, `cooldown.toml`, and the command line override it. A project that sets
`resolver.incompatible-publish-age = "allow"` turns Cargo's enforcement off, and cooldown then
imports no age.

**cooldown keeps that age out of the Cargo commands it runs itself.** When Cargo would enforce a
positive crates.io age, cooldown runs its Cargo commands with
`--config 'registries.crates-io.min-publish-age="0"'`, so the executor can move versions in and
out of the lock while it lands a plan. `COOLDOWN_CARGO_MIN_PUBLISH_AGE` sets the age those
commands pass to Cargo instead, outside cooldown's policy evaluation. Only the crates.io age is
lifted, since cooldown classifies crates.io releases alone; every other registry keeps its Cargo
settings.

## Consequences

- A project's Cargo publish age constrains what cooldown adopts, as a window a `cooldown.toml` can
  override, without breaking the executor. cooldown can therefore land a release a bare `cargo`
  refuses, when a higher-priority window admits it.
- A `cargo` command the user runs keeps enforcing the age natively. Cargo exempts the versions
  already in the lock from it, except in a full `cargo update`, which can take back a younger release
  that cooldown landed.
- The policy reader does not follow a Cargo config `include`, so it misses an age set in an
  included file. Dependency enumeration, lock verification, and staging refuse a config with an
  `include`, so such a project fails those operations rather than run with a missed age.

## Alternatives rejected

- **Run cooldown's Cargo commands with the native setting in force.** It is the obvious choice,
  but the hard cutoff breaks the stepwise executor as described above.
- **Ignore the native setting.** cooldown would then plan upgrades the project's own policy
  forbids.

## References

- `crates/cooldown-cargo/src/publish_age/mod.rs`.
- `cargo_min_publish_age_is_native_policy` in `crates/cooldown/tests/convergence_cargo.rs`.
