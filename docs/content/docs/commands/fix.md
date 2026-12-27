---
title: fix
description: "Roll back dependencies that are too young for their window to the newest version that has cleared it."
weight: 3
---

# `fix`

`fix` is the dual of [`upgrade`]({{< ref "upgrade.md" >}}): it **downgrades** each violating dependency to the newest version that has *already* matured past its cooldown, so [`check`]({{< ref "check.md" >}}) passes while the protection holds. It never moves a dependency forward, and it only touches dependencies that are actually in violation.

A version the [baseline]({{< ref "other.md" >}}) acknowledges is no violation, so `fix` does not downgrade it. The package manager can still downgrade it to satisfy what another package requires.

```sh
cooldown fix
```

When nothing is too fresh, `fix` is a no-op:

```text
Nothing to fix.

0 applied · 0 skipped · 0 errors · lock re-verified
```

When there are violations, each is rolled back to a matured version:

```text
 Package   From      To        Status        Reason
───────────────────────────────────────────────────
 left-pad  3.1.0     3.0.9     downgraded
```

A row that landed cleanly has an empty **Reason**: the status says it all. The summary line ends with what the run did to the lock, such as `lock re-verified`, or `dry-run (lock untouched)` under `--dry-run`.

## Rolling back a security bump

With the [advisory feed]({{< ref "../configuration/advisories.md" >}}) enabled, a pin that is itself an advisory's fix version resolves against the shorter security window — so most security bumps never reach `fix` at all. One that is younger than even *that* window still fails `check`, and `fix` still rolls it back to the newest matured version, which the same advisory may mark affected.

The verdict is deliberately unchanged: `fix` exists to make `check` pass, and `cooldown` is not a vulnerability gate. What the feed adds is that the trade is stated rather than made silently:

```text
warning [advisory_rollback] left-pad left-pad@3.1.0 is younger than its cooldown; rolling it back
to 3.0.9 re-enters GHSA-wcg3-cvx6-7396; the fix is no longer locked (pin or `baseline` it to keep it)
```

The warning describes a rollback that actually happened: it is attached to the batch that landed the downgrade, so a batch the apply rejects or the post-apply gate rolls back takes the warning down with it.

Whether the fix is gone is decided once the run is over, from the lock it leaves. One fixed version gets one warning naming every rollback off it, and none when the final lock still holds the fix through:

- **A later step or rerun** that locks the fixed version again.
- **Another copy** of the package that still binds it.

Where cooldown cannot read the final lock, the warning says it could not confirm whether that lock still holds the fixed version. That happens with:

- **A lock a build rewrote** after cooldown last checked it.
- **A lock whose versions cooldown cannot read yet.**

Under `--dry-run` and in `outdated` the warning speaks in the conditional (`would roll it back to 3.0.9, re-entering …`), like the rest of a dry run's report.

[`baseline`]({{< ref "other.md" >}}) is the way to keep the fix and still pass the gate: it acknowledges the young pin instead of undoing it.

## The whole-graph default

By default `fix` works on the **whole resolved graph** — the same surface `check` gates. A too-fresh **transitive** dependency is rolled back to the newest matured version the graph still allows, not just direct dependencies.

This is safe by construction: the graph floor *is* a version every requirer already accepts, and a mature direct dependency was built against versions from before the window anyway — so a fresh transitive it didn't ask for is the riskier state, not the rollback.

When the requirers of a too-fresh crate admit no matured release of it, Cargo's `fix` moves those requirers down too, each to its newest matured release that admits one, and walks further up when a requirer it moves is held in turn. The crate and its requirers land together or not at all. Here every `pin-project-lite` release below 0.2.19 that `tracing` 0.1.44 admits is yanked, so `fix` moves `tracing` to 0.1.35, whose `^0.2` admits the matured 0.2.6:

```text
 Package            From     To       Status       Reason
──────────────────────────────────────────────────────────────────────────────────
 pin-project-lite   0.2.19   0.2.6    downgraded
 tracing            0.1.44   0.1.35   downgraded   made room for pin-project-lite
```

A requirer moved this way was not too fresh itself, so its row names the crate it made room for, as `madeRoomFor` in `--json`. `fix` reads the requirements crates.io publishes for each release to choose these versions, whether or not Cargo enforces `min-publish-age`, and Cargo then confirms the whole set resolves. `upgrade` does the same for a crate its upgrade floats, but never moves a package it upgrades below the version it started from. The search takes the newest release that works at each step rather than trying every combination, and follows only requirements whose lowest admitted version it can name, so a crate can still be reported held where some other set of versions would work. Resolving is not building, so preview a large rollback with `--dry-run`.

On Cargo an older release can need an older major of a crate the project declares itself, as `serde` 1.0.228 needs `syn` 2 where the project asks for `syn = "3"`. `fix` then locks both majors and lists the one it added. The project keeps the major it asks for. `--fail-on-new-duplicate` leaves the too-fresh release in place instead. `upgrade` never adds such a second major: it holds the update that needs it.

`--transitive` relaxes this, mirroring `check`:

- **`--transitive hide`** — direct-only: ignore transitive dependencies entirely.
- **`--transitive allow`** — report too-fresh transitives but leave them in place; still fix direct dependencies.

## What `fix` won't silently do

`fix` is conservative — it reports, rather than forces, the cases where a downgrade would be wrong or impossible:

- **A graph-pinned transitive.** If no lower version satisfies the dependency's requirers and `fix` cannot move them, it reports the pin, naming the requirer whose requirement excludes the newest matured release `fix` could move to, and what stopped `fix`: an exact pin (`--downgrade-pinned` moves it), `--transitive allow`, a requirer the baseline acknowledges or one with no older matured release that admits it, or Cargo refusing the move. Outside Cargo `fix` does not move requirers. Address the dependency that forces the fresh pin instead of breaking resolution.
- **An exact pin.** A pinned violation is left in place with a warning, since a pin is a deliberate choice. Pass `--downgrade-pinned` to downgrade and rewrite it too. On the npm family this includes a pin in one install field beside a range in another (`"devDependencies": { "chalk": "4.1.2" }` beside `"dependencies": { "chalk": "^4.1.0" }`): the downgrade is held as `pin_held`, with a row naming the pin and `--downgrade-pinned`, and fails `fix --strict`. On pnpm a pin beside another workspace member's range stays held even under `--downgrade-pinned`; edit the pin to move it.
- **No matured fallback.** A violation with no older version to fall back to is reported rather than downgraded to nothing. The warning says why: no older version is known to have matured, every eligible one that has is yanked, or none is eligible (on another major, a prerelease, or past a declared bound).

## Locks the run stales itself

A `fix` that rewrites a manifest another project in the run resolves against (a root workspace's
`[workspace.dependencies]` read by a cargo-fuzz crate) stales that project's lock. As under
[`upgrade`]({{< ref "upgrade.md" >}}#projects-that-resolve-against-each-other), the run refreshes
such a lock instead of failing on it, reports a `stale_lock` warning naming the cause, and fixes
the refreshed graph like any other; a lock that was stale before the run began keeps the ordinary
`stale_lock` error. A downgrade that would leave such a lock unresolvable is held, naming the lock,
and `fix` retries the others without it.

## Flags

| Flag | Effect |
|---|---|
| `--transitive <mode>` | `allow` or `hide` — how to treat too-fresh transitive dependencies (see above). |
| `--downgrade-pinned` | Downgrade and rewrite exact-pinned dependencies too (off by default). |
| `--cargo-edge-policy <policy>` | cargo: `preserve` (default), `canonicalize`, or `none` — how lock edge bindings are treated after the re-resolve (see [upgrade]({{< ref "upgrade.md" >}}#lock-edge-bindings-cargo)). Config: `[tool.cargo] edge-policy`. |
| `--strict` | Exit `1` if the fix cannot complete cleanly. |
| `--fail-on-new-duplicate` | Cargo and pnpm: refuse a resolve that gives *any* package a second resolved copy instead of committing it with a `duplicate_copy` warning (see [upgrade]({{< ref "upgrade.md" >}}#whole-workspace-landings-pnpm)). On a tool without Cargo or pnpm's settlement guard the flag has no effect and the run says so. |
| `-n, --dry-run` | Resolve and print the plan; never mutate (env `COOLDOWN_DRY_RUN`). |

## `fix` versus `baseline`

Both clear a red `check`, but they mean different things:

- **`fix`** removes the risk — you end up on an older, matured version.
- [**`baseline`**]({{< ref "other.md" >}}) accepts the risk — you stay on the fresh version but record it as acknowledged, so `check` adopts it cleanly. Reach for `baseline` when you have a reason to trust the specific release and can't (or won't) roll back.
