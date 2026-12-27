---
title: FAQ
description: "Answers to common questions about windows, transitive dependencies, unknown ages, Renovate and Dependabot, and the npm latest tag."
weight: 8
---

# FAQ

## What is the default cooldown window?

**7 days.** Nothing younger than a week is adoptable until you say otherwise. Raise it repo-wide with one line — `min-age = "14d"` — or opt a package, registry, or ecosystem in or out with a [selector]({{< ref "configuration/selectors.md" >}}).

## Does `cooldown` block me from installing packages?

No. It doesn't intercept your package manager or your installs. It reasons about a **lockfile graph**, and you stay in control of when anything changes:

- **`check`:** reports and gates.
- **`outdated`:** shows what's available.
- **`upgrade` / `fix`:** move the lock deliberately.

## Is this a malware scanner?

No — it never inspects code. It is a *timing* control: it refuses to be the first to adopt a brand-new release, so the window in which a smash-and-grab attack is live and undetected passes before the code reaches you. Run it alongside `govulncheck`, `cargo audit`, and advisory feeds, which catch a different class of problem. See the [Security model]({{< ref "security.md" >}}).

That said, the timing control can consult the [OSV advisory feed]({{< ref "configuration/advisories.md" >}}): a candidate that fixes a published advisory is flagged instead of silently held, and can optionally clear a shorter security window. That makes the hold *visible and steerable* — it still doesn't gate on vulnerabilities.

## Why did `check` fail on a transitive dependency I don't control?

Because the resolved graph — not just what you declared — is the real risk surface, and a re-lock can pull a brand-new transitive in. You have options:

- **[`fix`]({{< ref "commands/fix.md" >}}):** rolls it back to a matured version.
- **`check --transitive allow`:** keeps it visible but non-fatal.
- **`check --transitive hide`:** gates direct dependencies only.

If the graph pins it and nothing lower satisfies its requirers, `cooldown` names the dependency forcing the fresh pin so you can address the cause.

## A dependency shows as `unknown-age`. What does that mean?

The release metadata gives no publish time, or `cooldown` cannot establish the age from the package's source. For example, a public registry's date says nothing about a private package with the same name. `check` warns by default and exits with 4 if you pass `--fail-on-unknown-age`.

## How is this different from Dependabot or Renovate?

Those tools *propose* updates; `cooldown` gates on *age*. They're complementary: let Renovate open the PRs, and let `cooldown check` make sure none of them adopts something too fresh. `cooldown upgrade` also only ever moves to versions that have already matured, so the two compose cleanly.

The one place they used to disagree is a security PR: Dependabot proposes a fix the moment it exists, and a plain age gate holds it like any other fresh version. The [advisory feed]({{< ref "configuration/advisories.md" >}}) resolves that — under its `shorten` mode a security fix clears a shorter window, and the pin a security PR just created stops failing the next `check`.

## Does it need network access?

By default, `cooldown` asks registries for release data. With `--offline`, it reads that data from the cache. If a required answer is missing, `check`, `upgrade` and `fix` exit with 4. `outdated` marks the row as an error. Its `--exit-code` flag still applies only to adoptable updates. In CI, prefer `--fresh` so the gate checks the latest data.

For [Go]({{< ref "tools/go.md#working-offline" >}}), run `cooldown outdated` online to save the
version lists. With a Go project selected, `upgrade --offline` and `fix --offline` exit with 2
before changing any project.

## Can I pin an absolute cutoff instead of a rolling window?

Yes — `freeze = "2026-06-01"` (or `--freeze`) evaluates against a fixed instant: nothing published
after that date is ever adoptable, no matter when the run happens.

What is frozen is the *publication-time* eligibility. The registry's *current* state still
applies:

- **An unpublished or yanked version** disappears.
- **The npm family's mutable `latest` dist-tag** still caps adoption (judged live by
  version-adopting commands, from a copy at most an hour old by read-only ones), so a maintainer
  retagging can change which frozen-eligible release the tag ceiling admits.
  `--no-respect-dist-tags` makes a frozen run tag-independent.

## How do I stay on TypeScript 5.x but keep taking 5.x updates?

Set a package-specific ceiling:

```toml
[tool.npm.package.typescript]
max-major = 5
```

This permits matured 5.x releases and holds 6.x even under `upgrade --major`. The `tool.npm`
qualifier limits the rule to npm projects; use `[package.typescript]` to cover pnpm, Yarn, Bun and
Deno as well. Alternatively, write
an explicit `<6` upper bound in `package.json`; that bound holds by default and can be crossed only
when you deliberately pass `--rewrite`.

## Why isn't the highest version on npm adoptable?

Because the registry's own `latest` dist-tag points below it. The tag is the maintainer's "this is
current" pointer — what a bare `npm install <pkg>` resolves to — so a stable release above it is
usually a premature or abandoned major the maintainer kept releasing below (a `17.0.0` published
months before the `16.x` line continued). `cooldown` holds such releases (`dist-tag latest 16.13.0`
in the table) instead of proposing a version the ecosystem itself would not install.
`--no-respect-dist-tags` (or `respect-dist-tags = false` under `[global]` or a command section in
`cooldown.toml`) is the deliberate escape hatch.

## Why did `upgrade` also *downgrade* some packages?

When advancing the graph would pull a too-fresh transitive in, `upgrade` reconciles it back down to a matured version so the resulting lock is gate-clean. A single `upgrade` run can therefore show both `upgraded` and `downgraded` rows — that's the whole-graph guarantee at work, not a mistake. See [`upgrade`]({{< ref "commands/upgrade.md" >}}).

## Is the Rust API stable?

No. The CLI (and its `--json` output, whose schema [`cooldown schema`]({{< ref "commands/other.md" >}}) prints) is the supported interface. The crates exist for the project's own binaries and integration tests and carry no stability guarantees.
