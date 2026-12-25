---
title: Poetry
description: "How cooldown reads Poetry projects, how it asks Poetry whether poetry.lock is current, and what it leaves unknown."
weight: 5
---

# Poetry

`cooldown` gates Poetry projects through `--tool poetry`.

## What it reads

A Poetry project is a `pyproject.toml` with its `poetry.lock`. Every package `pyproject.toml`
declares is a direct dependency, wherever it is declared:

- `[project]`
- an extra
- a PEP 735 dependency group
- a `[tool.poetry]` main, group, or legacy development table

## Registry

Publish times come from PyPI. A package that `poetry.lock` records another source for has an
[unknown age]({{< ref "../commands/check.md#unknown-ages-and-stale-locks" >}}), and `upgrade` and
`fix` leave it where it is.

## How it is driven

`cooldown` runs `poetry`, or the program `COOLDOWN_POETRY` names:

- **`check`:** proves the lock current, as described below.
- **`upgrade` and `fix`:** move a package with `poetry lock`, as described below.
- **`--build`:** runs `poetry install`.

### How `upgrade` and `fix` move a package

They land the planned version in `poetry.lock` and leave the declaration as you wrote it, with its
source, extras, markers and comments. A caret, tilde or lower bound that excludes the target gets
the target's version and keeps its operator: `^1.4` becomes `^2.0.0`. Everything else you wrote
holds a package:

- **An exact version,** such as `1.4.2` or `==1.4.2`, is `pinned`.
- **Any other constraint,** such as `<2`, `^1.4,<1.8`, `1.*`, `!=1.5` or `^1 || ^2`, holds without
  `--rewrite`.

`--rewrite` also raises the ranges that admit the target, and a constraint that excludes it becomes
`>=2.0.0`.

Poetry picks the version inside a range itself but keeps a locked one the range admits. So
`cooldown` first locks with the planned versions as exact constraints, then puts your constraints
back and locks again. That needs a stable Poetry 2.0 or newer, the first whose `poetry lock` keeps
the versions it need not move. Nothing is installed until `--build`.

A failed or interrupted run puts both files back. If `cooldown` is killed between the two locks,
`pyproject.toml` still names the planned versions exactly, so restore it from version control.

A package that `pyproject.toml` declares no version of, such as a transitive one, is `not_eligible`,
and so is one that `poetry.lock` holds several times for different environments.

### How `check` proves the lock current

`check` asks Poetry itself whether a `poetry.lock` is current. It needs a stable Poetry 2.3 or
newer, the first release whose content hash covers PEP 735 `[dependency-groups]`. An older or
prerelease Poetry leaves the lock `lock_unknown`.

It runs `poetry check --lock --no-plugins` in the project:

- with the `poetry` that `upgrade` runs (`COOLDOWN_POETRY` or `PATH`);
- with Poetry's cache directory set to one in `cooldown`'s cache directory;
- with Python writing no bytecode.

Poetry's check reads only `pyproject.toml` and the lock. So the probe needs no network, creates no
virtualenv, and leaves the project byte for byte as it was. Poetry's warnings, such as one about
deprecated `[tool.poetry]` metadata, do not fail the check.

Poetry refuses a lock whose content hash no longer matches `pyproject.toml`, or a missing lock.
That refusal is a stale lock that `--allow-stale-lock` waives, but only when it is Poetry's sole
error and everything else Poetry prints is a warning. Any other Poetry failure, such as an invalid
configuration or a missing README, is `tool_failed`.

## Edge cases

Poetry's content hash covers the declarations, not what the lock resolved them to. So the lock is
`lock_unknown` rather than current wherever the probe cannot establish that the declarations decide
the resolution and that `cooldown` judges what the lock resolved:

- no `pyproject.toml` at the project root, where Poetry would check an enclosing project instead;
- `pyproject.toml` or the lock changing while Poetry checks them;
- a `lock-version` that is missing or outside the formats Poetry's installer reads, a stable
  version from 1 up to but excluding 3, which Poetry's check passes but its installer refuses;
- a lock that lists no packages while `pyproject.toml` declares some;
- a URL, git, or path origin, including a `develop = true` path, in a declaration or in the lock's
  dependencies, whose content can change while its declaration stays the same;
- a locked package from any source other than PyPI, or a `[[tool.poetry.source]]` in
  `pyproject.toml`, since `cooldown` judges each package's age by its PyPI release;
- `project.dynamic` in `pyproject.toml`, which changes how Poetry combines the `[project]` and
  `[tool.poetry]` declarations;
- a plugin Poetry would load, required in `[tool.poetry.requires-plugins]` or installed in the
  project's `.poetry/plugins` directory;
- a lock whose content hash may not cover `[dependency-groups]`, which newer Poetry compares an
  older Poetry's lock without: any lock written by Poetry 2.2, one written by an older Poetry while
  `pyproject.toml` declares dependency groups, and one without a readable generator comment unless
  its `lock-version` predates 2.1 and no dependency group is declared.

A hand-edited version of a registry package in the lock still passes, since Poetry compares no
locked version, and `cooldown` evaluates the version the lock records.

uv and Poetry both own `pyproject.toml`, so at one root they take turns under `upgrade`, `fix` and
`--lock`; see [Several ecosystems at once]({{< ref "_index.md#several-ecosystems-at-once" >}}).

