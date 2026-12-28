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

cooldown reads versions and upload dates from the index recorded for each package in
`uv.lock`. For example, a PyTorch CPU build such as `2.6.0+cpu` gets its dates from the
CPU index. The policy key `[registry.pypi]` still applies to every uv index.

For a locked version, cooldown uses the file dates in the lock when available.
For indexes other than PyPI it reads the Simple API in JSON or HTML.
If the index omits upload dates, cooldown warns about the package. uv can refuse to
resolve the project under a cutoff when files lack dates. If a listing times out or
returns a login page, cooldown reports a lookup error. Check access and retry with `--fresh`.

Only uv can use its saved login. cooldown needs read access to the listing without that
login. uv may also need its own cache or access to the index to resolve the project.

uv's native cooldown is `exclude-newer`.
[`cooldown sync`]({{< ref "../commands/other.md#uv" >}}) writes the resolved policy into the
repository's `uv.toml` as `exclude-newer` and `exclude-newer-package`.

## How it is driven

`cooldown` runs `uv`, or the program `COOLDOWN_UV` names.

- **`check`** runs `uv lock --check` with your usual uv configuration and environment.
  If uv reports a stale lock, run `uv lock` in that project.
  With `--offline`, uv uses its local cache and reports an error if it lacks data to check the lock.
  You can judge a current lock under a different cooldown window with `--min-age` or `--freeze`.
- **`upgrade` and `fix`** ask uv to choose versions under cooldown's policy, including the
  window that admitted each planned change.
  They then ask uv to lock those versions with your usual settings and check the resulting graph.
  If uv cannot keep the selected versions, `cooldown` restores the files and reports the conflict.
- **`--build`** runs `uv sync --locked` so the install cannot change the verified lock.

A requirement is rewritten in the manifest that declares it, including a workspace member's
manifest unless that member is outside the project's directory.

uv and Poetry both own `pyproject.toml`, so at one root they take turns under `upgrade`, `fix` and
`--lock`; see [Several ecosystems at once]({{< ref "_index.md#several-ecosystems-at-once" >}}).
