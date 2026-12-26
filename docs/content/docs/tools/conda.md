---
title: conda
description: "How cooldown reads a conda-lock.yml, which registries it asks, and why it never changes one."
weight: 6
---

# conda

`cooldown` reads conda projects through `--tool conda` (aliases `mamba`, `micromamba`). It shows
what is outdated, but it cannot change the lock.

## What it reads

A conda project is a `conda-lock.yml`. The packages that an `environment.yml` or `environment.yaml`
beside it names are its direct dependencies. Without one, every locked package counts as direct.

## Registry

Publish times come from anaconda.org for conda packages and from PyPI for PyPI packages. A
package's age depends on its kind:

- **A conda package from conda-forge:** the upload of the newest build the lock names, since a
  version is rebuilt under the same number.
- **A PyPI package:** the newest upload of its version's files.
- **A package from another channel or index:** unknown.

For conda-forge, `cooldown` suggests versions with at least one build that has the label `main` and
was not withdrawn. A version with a word such as `rc` or `dev`, or a numbered letter as in 1.0b2, is a
prerelease. For another channel or label it suggests nothing.

## How it is driven

`cooldown` runs no conda command. `outdated` lists what is newer, `upgrade` holds every package with
one warning, and `fix` names each version that is too young. Change the lock with conda-lock itself.

## Edge cases

`check` cannot prove a `conda-lock.yml` current, so it reports the lock `lock_unknown`.
