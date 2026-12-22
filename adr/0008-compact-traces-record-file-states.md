# 8. Compact traces record file states and no TRACE diagnostics

**Status:** accepted · **Date:** 2026-12-22 · supersedes part of [0002](0002-compressed-compact-traces.md)

## Context

A compact trace ([0002](0002-compressed-compact-traces.md)) of a two-hour `upgrade` over a large
Cargo workspace was 13.8 GB expanded, against the "well under 100 MB" the traces page promises
([#354](https://github.com/romnn/cooldown/issues/354)). Content deduplication worked: repeated
bytes were `duplicate_of` references. But every read of an unchanged staged `Cargo.toml` still
wrote its own `artifact_started` and `artifact_finished`, 3.8 million of them, because the mutation
journal captures its files on every validation. The compact filter limited typed observations to
DEBUG but admitted ordinary TRACE diagnostics, so per-lookup cache diagnostics added another
350 thousand records, although the run already records their totals.

## Decision

**A compact trace records a state read when the file's content changes.** A state read is a
capture a run repeats to validate a file it already holds, such as the mutation journal's; the
producer marks it. The recorder keeps the hash of each path's last complete state read and leaves
out a later one of the same content, with all of its records, while no other capture of the path
came between and no earlier state read of it is still being written. Any other capture of the
path, such as an evidence snapshot that finds it missing, makes the next state read be recorded,
and so does an incomplete one. A recorded read of earlier content is `duplicate_of` the artifact
holding those bytes. Paths are absolute, so each staged copy of a project has its own states. A
capture that documents a copy, such as the source of a staged file, is no state read and is
recorded as before.

**A compact trace keeps no TRACE event.** DEBUG and higher diagnostics and every span stay, so the
records that remain keep their correlation.

**`--full-trace` is unchanged**: it records every read and every diagnostic.

## Consequences

- A compact trace grows with the file states a run observes, not with how often it reads them.
- A compact trace no longer shows how many times a file was read, and no per-lookup TRACE
  diagnostic; `--full-trace` shows both.
- The journal records no artifact for a file it finds missing, so a compact trace shows neither
  that absence nor a later read of the content the file had before it.
- Span chains repeated on every record and `cargo metadata` graphs recorded whole remain; they are
  measured separately before their encoding changes.

## References

- [Issue #354](https://github.com/romnn/cooldown/issues/354)
- `crates/cooldown/src/trace/layer.rs`
