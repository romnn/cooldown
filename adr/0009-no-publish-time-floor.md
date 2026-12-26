# 9. Publish times are taken as the registry reports them

**Status:** accepted · **Date:** 2026-12-26 · supersedes part of [0001](0001-default-run-traces.md)

## Context

cooldown kept the latest publish time it had seen of each version and refused an earlier one, so
that a registry could not backdate a release past its window. The documentation promised this, and
[0001](0001-default-run-traces.md) has `cooldown prune` keep the store as evidence. The store was
never written to disk, so the protection ended with each run
([#424](https://github.com/romnn/cooldown/issues/424)).

Saving it would have protected little. A registry sets its dates itself, so one it moves back later
is rare, and a date that is already wrong when cooldown first sees it stays wrong. In return, every
run would write every version of every package it looks up.

## Decision

**A release is as old as its registry says,** or as the lock says where the tool records publish
times there. There is no store of publish times and no comparison with an earlier answer, and
`cooldown prune` has none to keep.

## Consequences

- The security page says that cooldown cannot tell when such a date is wrong.
- A cached answer is replaced by a newer one, whatever dates it holds.
