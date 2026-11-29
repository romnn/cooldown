# 6. The Rust toolchain is pinned exactly

**Status:** accepted · **Date:** 2026-11-29

## Context

A floating `stable` channel changes under a project: a new Rust release adds lints, changes
formatting, or changes Cargo's behavior, on one machine before another and in CI before a
developer's checkout, or the other way round. cooldown's Cargo integration tests depend on Cargo's
behavior itself, such as the `min-publish-age` settings Cargo 1.100 stabilized
([0004](0004-no-native-cargo-publish-age.md)).

## Decision

**`rust-toolchain.toml` pins an exact Rust release**, with `clippy` and `rustfmt`. Local builds use
it through rustup, and CI reads its channel and installs the identical toolchain. mise does not
manage Rust, so its shims never shadow the compiler the pin selects.

## Consequences

- Development and CI compile, lint, format, and test with the same compiler and tools.
- Moving to a newer Rust is a deliberate change that bumps the pin and fixes whatever the new
  release finds.
- A contributor needs rustup, which installs the pinned toolchain on first use.

## Alternatives rejected

- **Track `stable`.** It would let a new release change lints or Cargo's behavior on one side
  only, and the Cargo integration tests rely on that behavior.
- **Provision Rust through mise like the other tools.** mise's shims would set the toolchain for
  nested `cargo` calls, which breaks `cargo +nightly` for `task unused`.

## References

- `rust-toolchain.toml`.
- The `mise.toml` header.
