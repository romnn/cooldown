---
title: check
description: "The CI gate: fail when any resolved dependency, direct or transitive, is younger than its window."
weight: 4
---

# `check`

`check` is the **fail-closed CI gate**. It evaluates the resolved lockfile graph — direct and transitive — and exits non-zero if anything is younger than its cooldown. It reads the lock as-is and never mutates it; `--lock` is the one opt-in exception.

```sh
cooldown check
```

{{< terminal "check" >}}

A clean run exits `0`. When a dependency is too fresh, `check` lists the violation and exits `1`. Here the same project under a 30-day window: four transitives are younger than that, and each row names its graph floor, the lowest version its requirers allow:

{{< terminal "check-violation" >}}

Because the gate is fail-closed, a non-zero exit is its contract — wire it into CI as-is and a too-fresh dependency stops the build. See [Exit codes]({{< ref "cli-reference.md" >}}#exit-codes) for what each code means.

## The risk surface is the resolved graph

`check` evaluates **direct and transitive** dependencies by default, because the resolved graph — not your manifest — is what actually ends up in your build. A [`floor`]({{< ref "../configuration/precedence.md" >}}) applies to transitive dependencies too.

A locked package that comes from Git, a URL or a registry `cooldown` does not read has no known publish time, and `check` does not judge it. The summary line counts such packages as `not judged`, and `--json` names each with its source under `unjudged`. They do not fail the gate. Workspace members and local directories are not among them.

For a too-fresh transitive you can't act on (a graph-held pin, or one you'd rather not block CI on), `--transitive` relaxes the gate — but the strict default stays opt-out, never opt-in:

- **`--transitive allow`** — keep too-fresh transitives visible but non-fatal.
- **`--transitive hide`** — skip evaluating transitive dependencies entirely (a direct-only gate).

## Flags

| Flag | Effect |
|---|---|
| `--transitive <mode>` | `allow` (visible, non-fatal) or `hide` (direct-only). Default: fail on too-fresh transitives. |
| `--all-artifacts` | Gate every artifact in a universal lock, not just the ones relevant to the current environment. |
| `--fail-on-unknown-age` | Fail (rather than warn) on dependencies with no known publish time. |
| `--lock` | Refresh lockfiles before checking (mutates lockfiles; ignored under `--dry-run`). Cargo runs `cargo update --workspace` (a missing lock is generated and the members' own requirements re-resolved; a locked version the manifests still admit stays put, one they no longer admit is re-resolved or dropped) and pnpm runs `pnpm install --lockfile-only`; the other tools, npm among them (re-lock with `npm install`), have no standalone refresh, say so with a warning, and read the existing lock as-is. Only the projects the run evaluates are refreshed (`-C incubator` refreshes the nested workspace's lock, not the enclosing one's), and every such project is refreshed before `--package` narrows the rows. A refresh the tool rejects is an error even under `--allow-stale-lock`, and `--offline` rejects the flag outright because the refresh needs the resolver's network access. The refresh is the tool's own resolve against the manifests as written, so [`[tool.pnpm] single-copy`]({{< ref "../configuration/selectors.md" >}}#toolpnpm-single-copy) does not judge it. |
| `--fail-on-stricter-native` | Fail (exit `2`) when repo policy overrides a *stricter* native cooldown value. Config: top-level `strict-native = true`. |
| `--no-fail-on-stricter-native` | Turn off a config-set `strict-native` (the only way to disable it on the CLI). |
| `--fail-on-advisory-source` | Fail (exit `4`) when the enabled [advisory feed]({{< ref "../configuration/advisories.md" >}}) yields no usable evidence — unreachable, unimplemented, or too stale to shorten — instead of warning. An uncovered ecosystem stays a warning. |

## Security-relevant pins

With the [advisory feed]({{< ref "../configuration/advisories.md" >}}) enabled, a locked version
that is itself an advisory's fix version is counted in the summary (`… · 1 security-relevant`) and
carries a `security` object in `--json`. Under the feed's `shorten` mode such a pin resolves
against the shorter security window, so merging a security bot's bump stops failing the next gate
run. The TTY Notes column adds `security window applied`, and the Cooldown cell names the advisory
that shortened it, so the shorter number cannot be mistaken for ordinary configuration.
`check` never *fails* because a pin is vulnerable — that job stays with `govulncheck` /
`cargo audit`, so exit `1` keeps exactly one meaning.

## Handling a red gate

When `check` goes red, there are three ways forward — covered in [Getting started]({{< ref "../getting-started.md#6-when-the-gate-fails" >}}):

1. **Wait** for the version to mature.
2. [**`baseline`**]({{< ref "other.md" >}}) it — acknowledge the specific version so `check` adopts it cleanly.
3. [**`fix`**]({{< ref "fix.md" >}}) it — downgrade the violating dependency to a matured version.

## Unknown ages and stale locks

- If the release metadata has **no publish time**, `check` reports `unknown-age`. It warns by default and exits with 4 under `--fail-on-unknown-age`.
- If `--offline` needs a registry answer the cache lacks, `check` reports an `error` and exits with 4 even without `--fail-on-unknown-age`. A cached list that omits the locked version counts as a miss.
- A package that is **not known to come from the public registry** `cooldown` reads has an unknown age too, since a public package of the same name says nothing about it. The page of each [tool]({{< ref "../tools/_index.md" >}}) says how it tells. `upgrade` and `fix` leave such a package where it is, and `upgrade` names it in a warning.
- A **stale or absent lock** is an error (exit `4`) by default, because gating an out-of-date graph is meaningless. The error names the project whose lock is stale (`Cargo.lock is stale in /repo/incubator; run …`), so in a repository with several lockfiles you know which one to refresh. `--allow-stale-lock` (or `COOLDOWN_ALLOW_STALE_LOCK`) demotes it to a warning and skips dependency evaluation for that project; the stale graph is never treated as checked. Only the tool's own stale-lock verdict counts:
  - **Go:** a diff from `go mod tidy -diff` for `go.mod` or `go.sum`.
  - **npm:** `npm ci`'s `EUSAGE` refusal of a lock out of sync with `package.json`, or of a missing lock.
  - **pnpm:** the frozen verification's `ERR_PNPM_OUTDATED_LOCKFILE`, `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`, `ERR_PNPM_NO_LOCKFILE`, or `ERR_PNPM_FROZEN_LOCKFILE_WITH_OUTDATED_LOCKFILE` refusal.
  - **Yarn Berry:** `YN0028` (the lockfile would be modified).
  - **Poetry:** `poetry check --lock`'s refusal of a lock whose content hash no longer matches `pyproject.toml`, or of a missing lock, when it is Poetry's sole error beside nothing but warnings.

  Any other verification failure, such as a registry, authentication, or configuration error, is a `tool_failed` error that `--allow-stale-lock` never demotes. Refresh in place with `--lock` when the project must be evaluated.

  In a [Go workspace]({{< ref "../tools/go.md#when-a-module-imports-a-sibling" >}}), `go mod tidy`
  ignores `go.work`. If it fails but Go can read the workspace graph, `check` still reports age
  findings for the module's locked versions. The verification error takes precedence over any
  violations, so the exit code is `4`.
- A lock whose **currency cannot be established** is reported `lock_unknown`, an error `--allow-stale-lock` does not waive. `check` establishes it for the locks of Cargo, Go, uv, Poetry, npm, pnpm, Bun, Yarn Berry, Yarn Classic, Bundler, Hex, Swift, and Deno, each verified by its own tool; every other lock, pip's `requirements.txt` among them, is always `lock_unknown`. Five of these checks have limits of their own:
  - **[npm]({{< ref "../tools/npm.md" >}}):** verifies a `lockfileVersion` 2 or 3 `package-lock.json` with `npm ci --dry-run`, which needs npm 10.5.1 or newer. A lock its check cannot cover, such as one beside an `npm-shrinkwrap.json`, under a configured `workspace` filter, or with an `overrides` entry naming another source than a registry range, is unknown rather than current.
  - **[Bun]({{< ref "../tools/bun.md" >}}):** verifies a text `bun.lock` with `bun install --frozen-lockfile --dry-run`, which needs a stable Bun 1.4.5 or newer. A lock its check cannot cover, such as one whose cache configuration is disabled, under an enclosing workspace, or whose workspace members or a member's version differ from what the lock recorded, is unknown rather than current.
  - **[Poetry]({{< ref "../tools/poetry.md" >}}):** verifies a `poetry.lock` with `poetry check --lock`, which needs a stable Poetry 2.3 or newer. A lock its check cannot cover, such as one with a URL, git, or path dependency, a package source other than PyPI, a project plugin, `project.dynamic`, an unsupported `lock-version`, or no packages while `pyproject.toml` declares some, is unknown rather than current.
  - **[Yarn Berry]({{< ref "../tools/yarn.md#checking-a-berry-lock" >}}):** Yarn itself verifies the lock, offline, in a throwaway copy of the project, so a lock that would need registry metadata to judge, or a configuration the copy cannot reproduce, is unknown rather than stale. `--lock` refreshes no Berry lock.
  - **[Yarn Classic]({{< ref "../tools/yarn.md#checking-a-classic-lock" >}}):** Yarn Classic verifies the lock by writing it in a confined throwaway copy. The lock is unknown where confinement is unavailable, under `--offline`, and wherever Yarn exits without writing it.
