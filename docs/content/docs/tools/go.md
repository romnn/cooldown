---
title: Go
description: "How cooldown reads Go modules, what the age of a version means, and how it runs go."
weight: 2
---

# Go

`cooldown` gates Go modules through `--tool go` (alias `golang`).

## What it reads

A Go project is a module: `cooldown` reads its `go.mod` and `go.sum`.

A module that a `go.work` lists is read and changed within that workspace, but judged by its own
`go.mod`. Where a sibling requires a newer version of the same package, the build has that one, and it
is reported for the sibling. A version that only dependencies require is reported for every module. So
check all modules of a workspace, not only the one you build.

`upgrade` holds a change that brings in such a version if it is too young for another module of the
workspace. A module that lets [advisories]({{< ref "../configuration/advisories.md" >}}) shorten its
window is not asked.

For a module that the `go.work` does not list, such as a `tools` module beside the workspace,
`cooldown` turns the workspace off.

## When a module imports a sibling

`go mod tidy` ignores `go.work`. A module can build in the workspace and still fail to tidy.
For example, `app` might import a package from an unpublished module in `lib`.
Even a `replace` in `go.work` is invisible to `tidy`.

If `go mod tidy -diff` reports an error instead of printing a diff, read Go's message to see why.
A network problem can also cause this error.

- `check` still reports age findings if Go can list the dependencies. It exits `4` even with
  `--allow-stale-lock` because it could not verify `go.mod` and `go.sum`.
- `upgrade` and `fix` skip changes to that module and exit `4`. Their dry runs do the same.
  This also holds back an update that would fix the module.
- `outdated` reports the problem once for the module and exits `0`.

If the sibling is unpublished, publish it or point `app/go.mod` at its directory.
For a sibling named `example.com/lib` in `../lib`, run these commands from `app`.

```sh
go mod edit -replace=example.com/lib=../lib
go mod tidy
```

## Registry

The age of a tagged version comes from the `Time` in the module proxy's `@v/<ver>.info`. That is
normally the time of the commit, so a new tag on an old commit passes the cooldown at once.

A pin of a commit, a pseudo-version, is exempt from the cooldown in `check`. `upgrade` keeps a direct
one, while an indirect one moves when another module requires a newer version.

`cooldown` asks the proxies `go env GOPROXY` prints, so a proxy saved with `go env -w` counts too.

It asks no proxy for a private module, one that `go env GONOPROXY` covers, which defaults to
`GOPRIVATE`. The age of a tagged version of such a module is unknown, and it has no registry.

## Finding other major versions

`outdated` and `upgrade --major` look for newer module paths such as `/v2` and `/v3`.
The search checks up to eight higher majors and stops early if two paths in a row have no
listed versions. `fix --major` can also roll back to an older module path.

For each module, `cooldown` waits up to five seconds for one path, and up to ten seconds each for
the newer and the older major versions. A failed request or a timeout does not end the search
while there is time left. Versions already found stay available.

A warning names the paths that got no answer and says if the time ran out before every path was
checked. Retry when the proxy is available to see versions you may have missed.

## Working offline

Run `cooldown outdated` online first. It saves the version lists that Go reports and the
release data that `cooldown` needs. An online `cooldown check` saves dates for locked versions
only.

A cached answer without a release date means the age is unknown. If a required answer is
missing from the cache, `cooldown check --offline` exits with 4 and `cooldown outdated --offline`
shows an error on the affected row.

If the cache lacks a list for another major version, `outdated --offline` still shows the
versions it found. It warns once for the whole run because even a recent online check leaves
no cached answer for paths the proxy could not find.

Run `cooldown outdated` online again if you change proxies or change an `exclude` or `replace`
rule for that module, even in a sibling project.

Both commands need a suitable Go toolchain already installed and the modules and checksums
that Go needs in its local cache. Go cannot download missing files or contact a checksum
database. Your checksum settings still apply.

`upgrade --offline` and `fix --offline` exit with 2 before changing any project if the selection
includes Go. Use `--tool` or `--dir` to select just the other projects.

## How it is driven

`cooldown` runs `go`, or the program `COOLDOWN_GO` names:

- **`check`:** proves `go.mod` and `go.sum` current with `go mod tidy -diff`, which needs Go 1.23
  or newer. A printed diff is a stale lock.
- **`upgrade` and `fix`:** move every planned module in one `go get <module>@<version> …`, so Go
  settles them in a single minimal version selection, then run `go mod tidy` once. A move to a new
  major version also rewrites the `/vN` import paths in the source.
- **`--build`:** runs `go build ./...`.

`cooldown` sets `GOFLAGS=-mod=readonly`, so listing modules and `--build` ignore a `vendor`
directory. After `upgrade` or `fix` moved a module, `cooldown` warns that `vendor` still holds the
old one. Run `go mod vendor` then, or `go work vendor` for a workspace's.
