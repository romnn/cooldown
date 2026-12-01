---
title: Documentation
description: "Every guide to cooldown: getting started, configuration, the commands, the supported ecosystems, CI, run traces and the security model."
toc: false
---

# Documentation

The [README](https://github.com/romnn/cooldown#readme) has the install, the main commands and the
configuration keys. These pages go further:

- **[Getting started]({{< ref "getting-started.md" >}})** - from installing `cooldown` to a passing
  CI gate.
- **[Configuration]({{< ref "configuration/_index.md" >}})** - the keys of `cooldown.toml`, scoping
  them per ecosystem, registry or package, how layers combine, exclusions and the advisory feed.
- **[Commands]({{< ref "commands/_index.md" >}})** - `outdated`, `upgrade`, `fix`, `check`, the
  smaller commands and every global flag.
- **[Supported ecosystems]({{< ref "tools/_index.md" >}})** - each package manager, what it reads and
  which program `cooldown` runs for it.
- **[Continuous integration]({{< ref "ci/_index.md" >}})** - the gate in GitHub Actions.
- **[Run traces]({{< ref "traces.md" >}})** - the records `upgrade`, `fix` and `outdated` keep, and
  how to read and prune them.
- **[Security model]({{< ref "security.md" >}})** - what a cooldown defends against and what it
  does not.
- **[FAQ]({{< ref "faq.md" >}})** - short answers to common questions.
