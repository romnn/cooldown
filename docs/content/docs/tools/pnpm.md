---
title: pnpm
description: "How cooldown reads pnpm-lock.yaml, works with pnpm's minimumReleaseAge, and runs pnpm."
weight: 9
---

# pnpm

`cooldown` gates pnpm projects and workspaces through `--tool pnpm`.

## What it reads

A pnpm project is a `package.json` with its `pnpm-lock.yaml`.

## Registry

Publish times come from the npm registry. A package counts as that registry's when the integrity
the lock records is one the registry lists for the version, so installing through a mirror changes
nothing. An entry without an integrity counts only when its record names that registry.
A package from anywhere else has an [unknown age]({{< ref "../commands/check.md#unknown-ages-and-stale-locks" >}}),
and `upgrade` and `fix` leave it where it is.

pnpm's native cooldown is `minimumReleaseAge`.
[`cooldown sync`]({{< ref "../commands/other.md#pnpm" >}}) writes the resolved policy into the
project's `pnpm-workspace.yaml` as `minimumReleaseAge` and `minimumReleaseAgeExclude`.

## How it is driven

`cooldown` runs `pnpm`, or the program `COOLDOWN_PNPM` names:

- **`check`:** proves the lock current with a frozen, lock-only install
  (`pnpm install --lockfile-only --frozen-lockfile`).
- **`--lock`:** refreshes the lock with `pnpm install --lockfile-only`.
- **`upgrade` and `fix`:** land each target exactly with one
  `pnpm update <name>@<target> … --lockfile-only --no-save` across the workspace, as
  [Whole-workspace landings]({{< ref "../commands/upgrade.md#whole-workspace-landings-pnpm" >}})
  describes.
- **`--build`:** runs `pnpm install`.

The native age gate in `upgrade` and `fix`, and the joint update, resolve in a private copy. A
successful result can change the checkout lock only while its resolver inputs still match. Joint
updates use the configured metadata cache. The age gate uses its own verification cache.

Workspaces with pnpmfile hooks require pnpm 11.28.1 or later on 11.x, or 12.8 or later on 12.x,
so pnpm keeps lock writes in the copy even when a hook changes its settings. The copy supports
a shared v9 workspace lock and project-relative inputs. Separate member lockfiles, branch
lockfiles, config dependencies, and local paths that leave the workspace can require a native
resolve outside cooldown.

The frozen check's refusals that count as a stale lock, which `--allow-stale-lock` waives:

- `ERR_PNPM_OUTDATED_LOCKFILE`
- `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`
- `ERR_PNPM_NO_LOCKFILE`
- `ERR_PNPM_FROZEN_LOCKFILE_WITH_OUTDATED_LOCKFILE`

Any other failure is `tool_failed`.

## Edge cases

[`[tool.pnpm] single-copy`]({{< ref "../configuration/selectors.md#toolpnpm-single-copy" >}}) names
the packages a pnpm resolve must never leave at two resolved copies.

Every npm-family tool owns `package.json`, so two of them at one root take turns under `upgrade`,
`fix` and `--lock`; see [Several ecosystems at once]({{< ref "_index.md#several-ecosystems-at-once" >}}).
