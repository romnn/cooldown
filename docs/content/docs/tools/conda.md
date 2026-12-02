---
title: conda
description: "How cooldown reads a conda-lock.yml, which registries it asks, and how it runs conda."
weight: 6
---

# conda

`cooldown` gates conda projects through `--tool conda` (aliases `mamba`, `micromamba`).

## What it reads

A conda project is a `conda-lock.yml`.

## Registry

Publish times come from anaconda.org for conda packages and from PyPI for PyPI packages: each
dependency is resolved against its own source.

## How it is driven

`cooldown` runs `conda`, or the program `COOLDOWN_CONDA` names:

- **`upgrade` and `fix`:** install each planned version with `conda install -y <name>=<version>`,
  which writes the active environment, not the project.
- **`--build`:** runs `conda list`.

`conda install` installs as it pins, so conda upgrades run one at a time across ecosystems; see
[Several ecosystems at once]({{< ref "_index.md#several-ecosystems-at-once" >}}).

## Edge cases

`check` cannot prove a `conda-lock.yml` current, so it reports the lock `lock_unknown`.
