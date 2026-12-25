---
title: Getting started
weight: 1
description: "Install cooldown, see what could update in a repository, move it forward within the cooldown, and gate CI on the result."
---

# Getting started

This guide takes a repository from no `cooldown` to a passing CI gate. Run every command from the
repository's root: `cooldown` finds the package managers there itself.

## 1. Install it

Pick one:

{{< tabs group="install" >}}
{{< tab name="brew" label="Homebrew" >}}

```sh
brew install --cask romnn/tap/cooldown
```

{{< /tab >}}
{{< tab name="mise" label="mise" >}}

```sh
mise use github:romnn/cooldown
```

{{< /tab >}}
{{< tab name="cargo" label="Cargo" >}}

```sh
cargo install --locked cooldown
```

This compiles `cooldown` from source, which takes a few minutes.

{{< /tab >}}
{{< /tabs >}}

Check that it is on your `PATH`:

```sh
cooldown --version
```

`cooldown` runs each ecosystem's own package manager, such as `cargo`, `uv` or `pnpm`, to read
and change its lock, so the ones your repository uses must be on `PATH`;
[Supported ecosystems]({{< ref "tools/_index.md" >}}) lists each one. It reads publish times from
the registries, so it needs network access unless you run it `--offline` against a warm cache.

## 2. See what could update

`cooldown outdated` detects the ecosystems in the directory, reads each lock, and prints one row
per direct dependency that has a newer version. Here it runs on the example project in the
repository's `examples/polyglot/cargo`, on a fixed date, with two flags:

- **`--tool cargo`** limits it to Cargo.
- **`--countdown soonest`** counts down to the next version to clear the window.


{{< terminal "outdated" >}}

The **Cooldown** column shows `age/window`: how old the candidate is, against the window it must
clear. The **Status** column says what you can do:

- **adoptable:** a newer version has cleared its window, so `upgrade` will move to it.
- **in cooldown:** a newer version exists but is still too young. `log` counts down to `0.4.30`,
  the next of its newer versions to clear the window.
- **exempt:** an `allow` rule waives the window for this package.
- **held:** `cooldown` will not move it on its own, and the cell says why, such as `pinned` for an
  exact `=` pin.
- **up-to-date:** already on the newest version. These rows are hidden unless you pass `--all`; the
  example's `cooldown.toml` turns them on.

A `⚠ fixes GHSA-…` mark names a security advisory the newer version fixes, when the
[advisory feed]({{< ref "configuration/advisories.md" >}}) is on. The summary line counts the direct
dependencies, and with `--transitive` the others too.

## 3. Move within the cooldown

`cooldown upgrade` moves each dependency to the newest version that has already cleared its
window, then re-locks. Preview the plan with `--dry-run` first:

{{< terminal "upgrade" >}}

It moves within the version range the manifest allows; `--major` also crosses major versions, as
in this run. A row it cannot move says why, such as the exact pin on `hex`. The `unpaired_move`
warning is a known issue with this example,
[cooldown#277](https://github.com/romnn/cooldown/issues/277).

Run it without `--dry-run` to write the lock. When a re-lock would pull in a transitive dependency
that is still too young, `upgrade` holds it back, so the new lock passes `check`.

## 4. Set your window

The default window is 7 days. A `cooldown.toml` at the repository's root changes it for every
ecosystem:

```toml {title="cooldown.toml"}
# Refuse any version younger than 14 days.
min-age = "14d"
```

[Configuration]({{< ref "configuration/_index.md" >}}) covers windows per ecosystem, registry and
package.

## 5. Gate CI

`cooldown check` reads the lock and fails when any resolved dependency, direct or transitive, is
younger than its window. The example passes its 7-day window:

{{< terminal "check" >}}

It exits with `0` here; [Exit codes]({{< ref "commands/cli-reference.md#exit-codes" >}}) lists
the others. In GitHub Actions, install `cooldown` and run the gate on every pull request:

```yaml {title=".github/workflows/cooldown.yaml"}
name: cooldown
on:
  pull_request:
  push:
    branches: [main]

jobs:
  cooldown:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      # Installs cooldown from its GitHub release.
      - uses: jdx/mise-action@v5
        with:
          mise_toml: |
            [tools]
            "github:romnn/cooldown" = "latest"
      # Fetches publish times again, so the gate never passes on a stale cache.
      - run: cooldown check --fresh
```

`check` also asks each package manager whether its lock is current, so the runner needs the
package managers of the ecosystems it gates. [GitHub Actions]({{< ref "ci/github-actions.md" >}})
covers scoping the gate and a weekly report.

## 6. When the gate fails

With a 30-day window (`--min-age 30d`), four transitive dependencies of the example are too young,
and `check` exits with `1`:

{{< terminal "check-violation" >}}

Each violation leaves three ways forward:

- **Wait** until it clears the window, the intended path for a real release.
- **Acknowledge it** with [`cooldown baseline`]({{< ref "commands/other.md#baseline" >}}), so
  `check` stops failing on that version.
- **Roll it back** with [`cooldown fix`]({{< ref "commands/fix.md" >}}), which moves it down to the
  newest version that has cleared its window. Each row's `graph floor` is the lowest version
  its requirers allow, so the rollback cannot go below it.

The [commands]({{< ref "commands/_index.md" >}}) go through what each one can do.
