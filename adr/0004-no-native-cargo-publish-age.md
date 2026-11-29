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
own evaluator with every other policy, so the project's setting is honored.

**cooldown keeps that age out of the Cargo commands it runs itself.** They run without the native
cutoff, so the executor can move versions in and out of the lock while it lands a plan. Only the crates.io age is lifted, since
cooldown classifies crates.io releases alone; the global age keeps guarding every other registry
untouched.

## Consequences

- A project's Cargo publish age constrains what cooldown adopts, the same as a `cooldown.toml`
  window, without breaking the executor.
- A `cargo` command the user runs keeps enforcing the age natively. cooldown's results respect it
  too, because the evaluator applied it.
- An age set in a config file that a Cargo config `include` pulls in is missed. Staging refuses an
  `include` before any mutation, so the only effect is a policy import that misses that age.

## Alternatives rejected

- **Run cooldown's Cargo commands with the native setting in force.** It is the obvious choice,
  but the hard cutoff breaks the stepwise executor as described above.
- **Ignore the native setting.** cooldown would then plan upgrades the project's own policy
  forbids.

## References

- `crates/cooldown-cargo/src/publish_age/mod.rs`.
- `cargo_min_publish_age_is_native_policy` in `crates/cooldown/tests/convergence_cargo.rs`.
