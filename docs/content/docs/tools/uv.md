---
title: uv
description: "How cooldown reads uv projects, how uv's exclude-newer works with it, and how it runs uv."
weight: 3
---

# uv

`cooldown` gates uv projects through `--tool uv` (aliases `pypi`, `python`).

## What it reads

A uv project is a `pyproject.toml` with its `uv.lock`.

## Registry

Every package is judged by its PyPI release, whichever index serves it.

uv's native cooldown is `exclude-newer`.
[`cooldown sync`]({{< ref "../commands/other.md#uv" >}}) writes the resolved policy into the
repository's `uv.toml` as `exclude-newer` and `exclude-newer-package`.

## How it is driven

`cooldown` runs `uv`, or the program `COOLDOWN_UV` names. Every re-lock and install passes the
project's resolved policy as `--exclude-newer` and `--exclude-newer-package` arguments, whatever
the configuration files say:

- **`check`:** proves with `uv lock --check` that the lock matches what the project declares. It
  passes the cutoffs the lock records, so a lock made with another window is current too, and
  `cooldown` judges the ages in it. A cutoff that only your uv configuration sets still makes the lock
  stale, as it does for uv itself, and `uv lock` settles that.
- **`upgrade` and `fix`:** re-lock with `uv lock`, naming each planned package with
  `--upgrade-package`, so uv moves others only where a planned one needs it. A requirement is
  rewritten in the manifest that declares it, a workspace member's included, unless the member is
  outside the project's directory.
- **`--build`:** runs `uv sync`.

uv and Poetry both own `pyproject.toml`, so at one root they take turns under `upgrade`, `fix` and
`--lock`; see [Several ecosystems at once]({{< ref "_index.md#several-ecosystems-at-once" >}}).
