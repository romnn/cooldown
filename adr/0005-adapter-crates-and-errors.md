# 5. One adapter crate per ecosystem, with typed errors in every library crate

**Status:** accepted · **Date:** 2026-11-29

## Context

cooldown supports many package managers, which share a core evaluator but differ in their locks,
registries, and native commands. Their errors reach users, the JSON report, and traces, and
callers branch on them: a stale lock, an offline cache miss, a lock conflict, and a tool failure
each lead to a different outcome.

## Decision

**Each ecosystem has its own adapter crate** (`cooldown-cargo`, `cooldown-go`, `cooldown-uv`,
`cooldown-pip`, `cooldown-npm`, `cooldown-rubygems`, `cooldown-hex`, `cooldown-maven`,
`cooldown-swift`, `cooldown-conda`). One crate holds the tools that share an ecosystem's registry
and version model: npm, pnpm, Yarn, Bun, and Deno live in `cooldown-npm`, and pip and Poetry in
`cooldown-pip`. Each adapter implements the ports `cooldown-core` defines, and the evaluator never
depends on an adapter.

**Every library crate returns the `thiserror`-derived `CoreError`.** Its variants are the cases
callers act on. `color-eyre` formats errors for the person at the terminal in the `cooldown`
binary alone, and no crate uses `anyhow`. Non-test code does not `unwrap`, `expect`, or `panic!`.

## Consequences

- A caller matches on what went wrong instead of on message text, and an adapter cannot hide a
  case in an opaque error.
- Adding an ecosystem means a new crate behind the existing ports, without touching the evaluator.
- A new failure that callers must tell apart needs a `CoreError` variant, which is a deliberate
  change to the core crate.

## Alternatives rejected

- **`anyhow` in the library crates.** Convenient, but callers could no longer tell a stale lock
  from a network failure without parsing messages.
- **One crate for every adapter.** It would couple ecosystems that share nothing, and make every
  build and test of one adapter compile all of them.

## References

- The Errors section of `AGENTS.md`.
- `crates/cooldown-core/src/error.rs`.
