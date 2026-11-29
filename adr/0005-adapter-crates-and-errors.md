# 5. Adapter crates per ecosystem, with a typed error contract

**Status:** accepted · **Date:** 2026-11-29

## Context

cooldown supports many package managers, which share a core evaluator but differ in their locks,
registries, and native commands. Their errors reach users, the JSON report, and traces, and
callers branch on them: a stale lock, an offline cache miss, a lock conflict, and a tool failure
each lead to a different outcome.

## Decision

**Adapters live in crates that group related tools** (`cooldown-cargo`, `cooldown-go`,
`cooldown-uv`, `cooldown-pip`, `cooldown-npm`, `cooldown-rubygems`, `cooldown-hex`,
`cooldown-maven`, `cooldown-swift`, `cooldown-conda`). npm, pnpm, Yarn, Bun, and Deno live in
`cooldown-npm`; Maven and Gradle in `cooldown-maven`; conda and pixi in `cooldown-conda`. uv has a
crate of its own, and pip and Poetry share `cooldown-pip`, reusing uv's PyPI client and version
model. Each adapter implements the ports `cooldown-core` defines, and the evaluator never depends
on an adapter.

**The ports and the shared application error contract use the `thiserror`-derived `CoreError`.**
Its variants are the cases callers act on. A library function outside that contract may return a
more specific error, such as a JSON or durable-write error, and `CoreError::Transient` may carry an
opaque cause. `color-eyre` reports errors to the person at the terminal in the `cooldown` binary
alone; library crates use it only in tests. No crate uses `anyhow`, and non-test code does not
`unwrap`, `expect`, or `panic!`.

## Consequences

- A caller matches on the class of error an adapter reports instead of on message text, though an
  underlying cause, such as a transient one, may stay opaque.
- Adding an ecosystem means a new crate behind the existing ports, without touching the evaluator.
- A new failure that callers must tell apart needs a `CoreError` variant, which is a deliberate
  change to the core crate.

## Alternatives rejected

- **`anyhow` in the library crates.** Convenient, but it removes the error type from every
  signature, so a caller would have to know which concrete errors to downcast to.
- **Put all adapters in a single crate.** It would couple ecosystems that share nothing, and make every
  build and test of one adapter compile all of them.

## References

- The Errors section of `AGENTS.md`.
- `crates/cooldown-core/src/error.rs`.
