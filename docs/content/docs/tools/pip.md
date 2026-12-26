---
title: pip
description: "How cooldown reads a requirements.txt, why its lock is never proven current, and how it runs pip."
weight: 4
---

# pip

`cooldown` gates pip projects through `--tool pip`.

## What it reads

A pip project is a `requirements.txt` with the files its `-r` lines include. Files that `-c` lines
include only limit versions, so their pins are not read.

## Registry

Publish times come from PyPI. A `requirements.txt` does not record where a package came from, so
its pins count as PyPI's only while nothing sends an install to another index. A second index, or
another one than `https://pypi.org/simple`, leaves every pin with an
[unknown age]({{< ref "../commands/check.md#unknown-ages-and-stale-locks" >}}), a mirror included,
and `upgrade` and `fix` leave the pins where they are. `cooldown` looks for one in:

- the file and the files it includes, where a file included from a URL counts as unknown;
- the `PIP_*` variables and pip's configuration;
- uv's index settings, since `uv pip` installs the file as well.

## How it is driven

`cooldown` runs `pip`, or the program `COOLDOWN_PIP` names:

- **`upgrade` and `fix`:** rewrite each pin in the file that holds it, as long as that file lies in
  the project's directory. A package pinned at one version per Python version moves pin by pin.
- **`--build`:** runs `pip install -r requirements.txt`.

## Edge cases

A `requirements.txt` has no native notion of being current, so `check` always reports a pip
project's lock as `lock_unknown`.
