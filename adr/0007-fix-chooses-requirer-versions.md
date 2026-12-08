# 7. `fix` chooses the requirer versions that make room; the resolver only verifies them

**Status:** accepted · **Date:** 2026-12-08

## Context

`fix` lowers a too-fresh crate to the newest matured release its resolved graph admits. The graph's
floor describes what the *locked* requirers demand, not what their older releases do, so when every
matured release sits below that floor the crate is held, even where moving a requirer down would
admit one (#301: `tracing` 0.1.44 requires `pin-project-lite ^0.2.9`, every admitted release below
the too-fresh 0.2.19 is yanked, and `tracing` 0.1.35's `^0.2` admits the matured 0.2.6).

A first attempt let Cargo choose the requirer versions: it released the requirers Cargo blamed in a
refused precise pin and inferred afterwards what had moved and why. Cargo does not know cooldown's
policy, so that design moved requirers to versions no policy had admitted, could not name the
reason for a move, and kept needing guards for what Cargo chose.

## Decision

**cooldown chooses every version that moves, and the resolver accepts or refuses the whole set.**
When a too-fresh crate is held by its graph, the executor's room search lowers each requirer that
excludes the crate's newest matured release to the newest release its own policy admits that
admits the moved crates it requires, preferring one its own requirers already admit, and walks up
when a moved requirer is held in turn. A requirer's locked requirement comes from the graph's hold
edges; an older release's comes from the tool's per-release requirements
(`ReleaseFetcher::releases_admitting`), which on Cargo are the crates.io index lines cooldown
already reads. Those only propose and order rooms.

A room is applied as one batch that lands whole or is restored, and only when the round's ordinary
downgrades land nothing. Its requirer rows name the crate they made room for. In `upgrade`'s
reconcile, rooms are made only for violations the trial introduced, and never move a package the
trial upgrades below the version it started from.

## Consequences

- `fix` moves requirers on Cargo with crates.io requirements, whether or not Cargo enforces a
  publish age (ADR 4 stays). Other tools keep reporting the requirer that holds the crate.
- The search takes the newest working version at each step and does not backtrack across
  requirers, so an unusual requirement shape can leave a crate held although some set of versions
  would work. The held warning says what stopped the search, never that no set exists.
- Cargo stays the judge of features, targets and `links`: a room it refuses is restored, and at
  most three rooms per held crate are tried in a round.
