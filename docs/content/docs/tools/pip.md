---
title: pip
description: "How cooldown reads a requirements.txt, why its lock is never proven current, and how it runs pip."
weight: 4
---

# pip

`cooldown` gates pip projects through `--tool pip`.

## What it reads

A pip project is a `requirements.txt`.

## Registry

Publish times come from PyPI. A `requirements.txt` does not record where a package came from, so
its pins count as PyPI's only while nothing sends pip to another index. An index option in the
file, in a file it includes, in a `PIP_*` variable or in pip's configuration, a mirror's included,
leaves every pin with an [unknown age]({{< ref "../commands/check.md#unknown-ages-and-stale-locks" >}}),
and `upgrade` and `fix` leave the pins where they are.

## How it is driven

`cooldown` runs `pip`, or the program `COOLDOWN_PIP` names:

- **`upgrade` and `fix`:** rewrite each package's pin in `requirements.txt`.
- **`--build`:** runs `pip install -r requirements.txt`.

## Edge cases

A `requirements.txt` has no native notion of being current, so `check` always reports a pip
project's lock as `lock_unknown`.
