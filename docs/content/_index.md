---
title: cooldown
description: "A dependency-cooldown CLI: refuse to adopt any dependency version younger than a minimum release age, across package managers, from one policy."
toc: false
intro:
  lead: Malicious package releases are usually caught and pulled within days. `cooldown` keeps them out of your builds until then, by refusing any dependency version younger than a **minimum release age**.
  ecosystems: Works with Cargo, Go, npm, pnpm, Yarn, Bun, Deno, uv, pip, Poetry, conda, pixi, Bundler, Hex, Maven, Gradle and SwiftPM, from one `cooldown.toml`.
  install:
    - via: Homebrew
      command: brew install --cask romnn/tap/cooldown
    - via: mise
      command: mise use github:romnn/cooldown
    - via: Cargo
      command: cargo install --locked cooldown
---

{{< terminal "hero" >}}

`cooldown outdated` in a Cargo project with a 7-day window: five updates are old enough to adopt,
two are still too young, and two of them fix a security advisory.

## How it works

1. `cooldown` finds the package managers in a directory and reads each lock, transitive
   dependencies included.
2. It looks up when every version was published on its registry and compares that age with the
   window: 7 days unless `cooldown.toml` sets another.
3. `upgrade` never moves to a version that has not cleared its window, and `check` fails when the
   lock already holds one.

## Get started

In a repository with a lock:

```sh
# Move every dependency to the newest version that has cleared its window.
cooldown upgrade
# Fail, in CI, when the lock holds a version that has not.
cooldown check
```

Continue with:

- **[Getting started]({{< ref "docs/getting-started.md" >}}):** from installing to a CI gate.
- **[The README's configuration](https://github.com/romnn/cooldown#configuration):** a
  `cooldown.toml` with every common key.
