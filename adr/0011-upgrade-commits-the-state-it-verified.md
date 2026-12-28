# 11. Upgrade commits the state it verified

**Status:** accepted · **Date:** 2026-12-28

## Context

A resolver can move a dependency because a sibling was requested, even when it holds that sibling.
Reapplying only the successful requests can produce a different lock and lose verified upgrades.

## Decision

Each trial starts from the same baseline.
Keep its verified files, graph, policy state and report together.
Replace the winner only when a trial preserves every landed move or supersedes it and adds a move.
Install the winning files without resolving again.

## Consequences

The search retains one winning snapshot while it tries alternatives.
Restore and install check the entire write set against the last state cooldown owns.
Only files whose contents, permissions or existence differ are replaced.
