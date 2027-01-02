# Changelog

## Unreleased

- **Swift: `outdated` and dry runs leave the build folder that `SWIFTPM_BUILD_DIR` names alone.**
- **Swift: an update from a package mirror is no longer called blocked,** also when the mirror's
  repository has another name.
- **`upgrade --major` installs an update on the current line when a crate that is released together
  with it cannot take the new major yet.** Before, both stayed, also for a security fix.
||||||| parent of 8bc5050 (fix(upgrade): keep the refused release in the report when an older one lands)
- **Cargo: `upgrade` says why it refused a newer release if it installs an older one instead.**
  `--strict` fails for such a release like for any other held update.

## v0.3.0

- **`upgrade` and `fix` take less time in large Cargo workspaces.**
- **Cargo can upgrade a transitive crate across release lines when all its dependents allow it.**
  See the target with `outdated --transitive` and take it with `upgrade --major`.
- **Cargo keeps or reports a crate's binding to a dependency even when the crate itself upgrades.**
- **`upgrade --major` reports a security fix on the current line when the resolver tries and refuses it.**
  On Cargo, the row also shows when another crate in the same release finishes cooling down.
- **`upgrade` keeps verified upgrades even when another candidate stays held.**
  It installs the lock that passed verification without asking the resolver to reproduce it.
- **Rollbacks leave unchanged files untouched.**
  This saves a write and sync for each unchanged manifest in a large workspace.
- **For pnpm, `upgrade` and `outdated` name the catalog, override or patch that blocks an update.**
  cooldown skips those requests and can still try a version the catalog allows.
- **When pnpm settings block an update, `upgrade` names the entry to edit even for exact pins and major upgrades.**
- **pnpm: a skipped update also mentions an override with versions in its key,** such as
  `chalk@4>ansi-styles@4`, if it asks for the old version.
- **cooldown reuses successful pnpm settings queries for the same project during a run.**
  It asks again when the project settings files change.
- **Breaking:** **`fix --strict` fails for every package that stays too young,** also when a catalog,
  a declared range or another copy of the package holds it.
- **uv: a lock that `upgrade` or `fix` rewrote passes `uv lock --check` under the project's own
  settings.** Before, uv called it stale in every project without the same cutoff.
- **`--offline` keeps uv offline too.** A cache miss during lock verification is an error.
- **Breaking:** **uv: `check` fails for a lock that uv itself calls stale.** Earlier versions left such
  locks behind and accepted them. Run `uv lock` once in the project.
- **uv upgrades respect the window that a package pattern gives a dependency.**
- **`upgrade` and `fix` succeed for a project with a package from a registry that cooldown does not
  read.** They exited with 4 on every run. The package stays where it is, and `upgrade` names it.
- **`fix` reports a package that is too young even if no release list has its locked version.**
- **uv: `check` takes a version that only another package needs for transitive,** also if the project
  declares another version of the same package. So `--transitive hide` no longer fails for it.
- **uv upgrades packages that PyPI does not have, such as PyTorch CPU builds.**
  Their versions and dates come from the index in `uv.lock`.
- **uv: a package from an index without upload dates no longer blocks every other upgrade.**
- **Breaking:** **Go uses only local caches with `--offline`.**
  If you select a Go project, `upgrade` and `fix` exit with 2 before changing any project.
- **Traces hold no logins from URLs in manifests and locks,** such as an index in `pyproject.toml`.
  Delete older traces if yours have one.
- **Go: the settings that cooldown asks `go` for are no longer written to traces,** since a proxy can
  have a login in its URL. Delete the traces of v0.2.0 if yours has one.
- **Swift: `fix` finds an older version of a package also on a later page of GitHub's releases.**
- **Swift: `outdated` and dry runs no longer call every update blocked.** `upgrade` and `fix` work in a
  fresh clone too, without a `.build` folder.
- **Breaking:** **`--offline` reports an error when the cache lacks required release data.**
  `check`, `upgrade` and `fix` exit with 4, and `outdated` marks the affected rows as errors.
- **Go: `outdated` and `upgrade --dry-run` work with a `replace` that names a linked folder,** and with
  packages in a folder named `vendor` or `testdata`.
- **Go: `upgrade` respects the windows of the other modules in a workspace** when it brings in a version
  that no `go.mod` requires. Before, the next `check` could fail for one of them.
- **Go: `outdated` and `upgrade --dry-run` use the workspace also if its `go.work` names the module by an
  absolute path, or `GOWORK` names the file.** They ignored it, and could name another version than
  `upgrade` picks.
- **Go workspace modules still show age findings in `check` when `go mod tidy` fails.**
  `upgrade`, `fix` and `outdated` explain once per module why they cannot plan changes.
- **Go: `upgrade` no longer picks a retracted version when Go names no versions of a module.**
  The module stays where it is, with a warning if Go gave no answer. If Go cannot list the versions of a
  project at all, its modules are errors.
- **Go: `upgrade` leaves a module that a `replace` puts in place of another one, and names the `replace`.**
  Such a row no longer fails `upgrade --strict`.
- **Go: `upgrade --major` no longer picks a retracted version of another major.** Go names the versions of
  every major now, and the proxy only shows which majors exist.
- **Go keeps looking for other major versions when a proxy request fails or times out.**
  A warning names the paths it could not check.

## v0.2.0

- **Go: `fix`, `upgrade` and `outdated` keep an edit to `go.mod` or `go.sum` that is saved while they
  look up versions,** instead of writing back the file as it was before.
- **Go: `outdated` and `upgrade --dry-run` no longer fail for a module that a `replace` takes from a
  directory beside it.** For a module of a `go.work` they now offer the version that `upgrade` picks
  within the workspace.
- **`--fresh` no longer uses the cached copy of a registry document that the registry calls
  unchanged,** so a changed cache directory cannot make a too fresh release pass. Every document is
  downloaded in full.
- **An `upgrade` no longer reports a package as held once another of its moves answered the hold,**
  by carrying the package to its target, past it, or out of the lock. The row or warning goes, the
  package's own move is reported instead of hidden, and `--strict` passes.
- **A `freeze` holds for every kind of update,** also where a config file sets a window per kind,
  such as `min-age = { default = "14d", patch = "7d" }`, which let a patch released after the freeze
  through. Only a per-kind window from a higher layer or a more specific rule wins over it.
- **`fix` and `upgrade` no longer say that there was nothing to do after changing a lock whose changes
  they cannot list,** as a run of several rounds on Go does.
- **`outdated` says why a row failed.** The row said only `error`, and the reason was in `--json`
  alone.
- **`upgrade` no longer warns of a too fresh release that was locked before, nor fails `--strict` for
  it,** when it also had to move a transitive it pulled in back down. `check` and `fix` report it.
- **A project that runs twice in one `upgrade` or `fix` reports what it holds once,** as its last
  pass decided it. A change that only the second pass lands is no longer reported as held, and no
  longer fails `--strict`.
- **A plain Cargo `upgrade` no longer rewrites a requirement tighter than a caret, such as `~2.6`,
  `=1.9` or `2.6.*`,** and a step between two `0.0.z` releases now needs `--major`, since Cargo
  treats them as incompatible. An update past such a requirement is held as `declared_bound_held`
  until `--rewrite`, like one past `<3`, with `--major` as well.
- **A Cargo requirement keeps its upper bound when only its lower one moves.** `fix` lowers
  `>=1.4.2, <1.6` to `>=1.4.1, <1.6` instead of refusing it, and `upgrade --rewrite` writes
  `>=1.9.3, <2` instead of `^1.9.3`.
- **`check`, `fix`, `upgrade` and `outdated` no longer miss a release published after its version
  list was cached.** A locked version the cached list lacks is looked up in the registry, and a
  registry that cannot be reached is an error instead of an unknown age. The files of a PyPI release
  are looked up again after an hour instead of a week.
- **Go: under `--offline`, an answer that is not in the cache is an error, as for the other tools.**
  `outdated` called such a module up to date, and `check` passed a locked version of unknown age.
- **`outdated` and `check` say when they found nothing to evaluate,** and name the locks they read.
  `outdated` used to say `All dependencies are up to date` then.
- **`check` no longer calls a current `uv.lock` stale because it was resolved with another window, or
  with none.** It judges the ages in the lock instead, so `baseline` works for uv projects too.
- **`upgrade --transitive allow` and `hide` no longer move a declared package past its window.** On Go, an
  update that needed a newer version of another package in `go.mod` did so, and the next `check` failed.
- **`fix` rolls a too fresh security fix back to a version that `check` accepts.** With
  `mode = "shorten"` it judged the older versions by the shorter window of the fix.
- **`fix --package` no longer leaves another package too young.** It holds a downgrade whose resolve moves a
  package outside the selection to a too-fresh version.
- **`upgrade --rewrite` rewrites a requirement that a uv workspace member declares.** Such a package
  used to be held for good.
- **`check` and `baseline` read a large `uv.lock` once instead of once per package.**
- **`outdated` and `upgrade --dry-run` no longer fail for a package in a directory named `target` or
  `venv`,** which is an ordinary name in Go, for example.
- **On Windows, `outdated` and `upgrade --dry-run` no longer fail for a Cargo project with a path
  dependency outside its root,** since previews now run in the same staged copy as on Linux and
  macOS.
- **A renamed Cargo dependency, such as `bits = { package = "bitflags", … }`, now takes major
  upgrades and `--rewrite`,** instead of being held by its own requirement. An entry that merely
  uses the crate's name for another package is no longer edited in its place.
- **A Cargo `upgrade --major` takes the newest matured release on the current major when the new
  major cannot land,** as `upgrade` without `--major` does and as npm projects already did. The
  held major keeps its row and its reason.
- **Swift: `upgrade` and `fix` land the version they plan.** Swift was told only which package to
  move and took the newest release, so `fix` never rolled one back.
- **A Cargo `upgrade` or `fix` holds a change that would leave another workspace's lock
  unresolvable,** such as a nested workspace that path-depends on a member, instead of publishing
  the edit and failing at that workspace. The held row names the lock and the conflict.
- **A Cargo `fix` rolls a too fresh crate back even when the older release needs another major of a
  crate the project declares,** and lists the copy it adds, instead of leaving `check` red. The
  project keeps the major it asks for, and `--fail-on-new-duplicate` still refuses the copy.
- **`upgrade` and `fix` no longer fail on a Cargo project with an unused local `[patch]`, or with a
  path dependency that inherits from a workspace** nested inside the project or named by the
  dependency's `package.workspace`.
- **Gradle projects written in Kotlin or with a version catalog are upgraded.** `cooldown` found direct
  modules only as text in `build.gradle`, and now treats every locked module as direct.
- **`check` says how many locked packages it did not judge,** because they come from Git, a URL or a registry
  it does not read. `--json` names each with its source under `unjudged`, which makes the schema version 11.
- **Cargo `upgrade` and `fix` support a `[patch]` with a local path in `.cargo/config.toml`,** in the
  project, a parent directory or the Cargo home.
- **Cargo: the error for an absolute `path` to a workspace member says what to do.**
- **Hex packages are no longer hidden because `mix.exs` is written another way.** When its `deps` are not
  one literal list, every locked package counts as direct.
- **uv: `upgrade` moves only the packages it planned, and others only where a planned one needs it.**
  It used to move every package as soon as one could, across majors without `--major`, past
  `--package`, and to releases a longer window per kind still held.
- **A package that has to move along with a planned upgrade is judged by the step it takes,** for
  every tool. The upgrade is held when a window per kind still holds that step, or when it takes a
  package you declare to another major without `--major`.
- **A retired Hex release is never a target,** like a yanked one elsewhere.
- **A gem locked for several platforms is one row.** `outdated` called all but one of them blocked, and
  the counts were too high.
- **pnpm upgrades no longer drop a resolved upgrade because a parent of an earlier move changed
  its version or peers.** `outdated`, `upgrade` and `fix` now follow a transitive copy through the
  dependents that moved with it, so such a move is a row of its own instead of a removed and an
  added version, and an upgrade held because its trial lost an earlier move names that move.
- **Go: `fix` rolls back a direct dependency that no other module requires.** It kept the version that was too
  young and said that no older one had matured.
- **Go: a release candidate of a `+incompatible` module is no stable release.** `upgrade` moved
  `github.com/docker/cli` from v29.8.2 to v29.9.0-rc.2.
- **Go: cooldown asks the proxies Go itself asks, and none for a private module.** It follows
  `GOPRIVATE`, `GONOPROXY` and what `go env -w` saved, so a private module's path no longer goes to
  the public proxy.
- **conda: a `conda-lock.yml` is read as conda-lock writes it.** Its packages were not found, so
  `outdated` called everything up to date. A pin is now dated by the builds the lock names.
- **conda: `upgrade` and `fix` hold every package and run nothing.** They ran `conda install`, which
  changed the active environment and never the lock.
- **conda and pixi: updates to versions such as `jpeg` 9e, `tzdata` 2026e and `r-matrix` 1.7_6 are found.**
  The letter of `tzdata` 2025b no longer makes it a beta.
- **conda and pixi: only what conda-forge offers is suggested.** Builds that were withdrawn, or that need
  a label such as `jupyterlab_rc`, are left out, and they no longer make a version look older.
- **A slow resolve in one tool no longer stalls the others:** each tool of a run now works on its
  own task, so a finished pnpm command is picked up while Cargo is still computing.
- **`--fresh` asks the registries even when the config or `COOLDOWN_OFFLINE` says offline.** It was
  ignored without a word. Both on one command line, or both in the config, are now an error.
- **Boolean environment variables take `1`/`0`, `true`/`false`, `yes`/`no` and `on`/`off`.**
  `COOLDOWN_OFFLINE=false` turned offline mode on, and `COOLDOWN_OFFLINE=1` was refused.
- **A Cargo `upgrade` holds the one change whose lock Cargo can no longer resolve, instead of
  blaming its conflict on every change tried after it.** The other changes land, without a refused
  retry for each of them.
- **`fix` and `upgrade` skip acknowledged versions when they plan downgrades.** `upgrade --package` also
  skips the versions already locked for the packages you did not select.
- **`baseline --prune` deletes only entries it judged.** A run for one project, tool or package used to
  delete all others, with the `reason` and `until` written by hand.
- **`baseline` fails when a version cannot be looked up,** and leaves the file as it was. An unreachable
  registry used to empty it with exit `0`.
- **Compact traces of long runs are far smaller:** a file cooldown re-reads to validate it is
  recorded once per state instead of on every read, and per-lookup TRACE diagnostics stay in
  `--full-trace`.
- **`outdated`, `upgrade` and `fix` exit as soon as their result is printed.** They used to wait seconds
  for the trace to compress, which is now about 1.4 times as large.
- **A trace holds the contents of manifests and locks alone,** and the length and digest of every other
  file, which may hold a password. `pip.conf`, `uv.toml`, `.bundle/config`, `gradle.properties` and
  `.cargo/config.toml` used to be recorded whole. Run `cooldown prune --older-than 0d` to delete old
  traces.
- **A rejected batch recovers faster:** the subset whose recovery trial just succeeded is kept as
  that trial applied it instead of being applied a second time, and a set that failed twice is split
  instead of being tried at every step towards the culprit.
- **Cargo upgrades respect the project's `rust-version` where Cargo does,** with resolver 3 (the
  default since the 2024 edition) or `resolver.incompatible-rust-versions = "fallback"`. `outdated`
  and `upgrade` offer the newest matured release that keeps the declared Rust working, and a newer
  one is held as `rust_version_held`, saying which Rust it needs, instead of being pinned and then
  moved back by the next `cargo update`. `schemaVersion` is now `11`.
- **Cargo upgrades release a locked blocker whichever side of a version conflict Cargo prints
  first,** so the preferred target is unlocked before the run settles for an older release.
- **npm: projects that use `@prisma/client` or `renovate` work again.** Their registry documents had
  outgrown the limit of 64 MiB, and every command failed.
- **pnpm upgrades no longer claim a dependent's range caps a target the trial did not reach;** the
  row is a `resolver_conflict` that blames no package and says where the copy settled and which
  dependent still binds it.

- **Swift: a pin older than the newest 100 releases is judged too.** cooldown read only the first
  page of GitHub's list. Set `GITHUB_TOKEN` to raise GitHub's limit of 60 requests an hour.
- **A request with a registry login follows no redirect that another server sends.** It follows
  redirects on its own server and one to another, which does not get the login.
- **Cargo upgrades no longer report a transitive move as landed when Cargo refused it but another
  consumer already bound the target,** such as a `0.0.8` copy kept beside an existing `0.0.9`; the
  move is held instead.

- **`upgrade` no longer reports `lock re-verified` when a project's lock could not be refreshed
  after the run changed a manifest it resolves against, or when a later project staled the lock of
  a project whose pass failed.** A failed refresh names the lock and the files that changed under
  it, and an error that stopped a whole project now names that project in the terminal.

- **Interrupting `upgrade` or `fix` now ends the run promptly with one interruption error,**
  instead of trying the remaining candidates and reporting the interruption once per candidate.
- **Go: `check` and `upgrade` see a module that the repository's `go.work` does not list.** They read a
  listed module in its place. With `GOWORK` set to a file, `outdated` and `upgrade --dry-run` no longer
  fail, and in a workspace `upgrade` picks among the versions `go` lists, without retracted ones.
- **Go upgrades a shared dependency in every workspace module that requires it.** It moved the first
  `go.mod` and left the others behind. Each module is now judged by its own `go.mod`.
- **Go: a module with a `vendor` directory works.** Every command failed there. `upgrade` and `fix` now
  also say when `go mod vendor` is due.
- **A Cargo upgrade held because the target no longer has an enabled feature, or would add a
  second package linking the same native library, now says so on its row,** naming the feature
  and who enables it, or the library and both packages, instead of only `failed to select a
  version`.
- **The docs no longer promise that a backdated release is rejected.** The record of publish times
  behind that promise was never saved, so it ended with each run, and it is gone.
- **pnpm `duplicate_copy` warnings for a package that already had several versions now list every
  version before and after the run,** and name what holds or requires each copy, the ones that
  stayed included.
- **`sync` no longer warns that a package rule is missing from a tool's native config when the
  rule's pattern cannot name a package of that tool,** such as `[package."@scope/*"]` for Cargo
  and uv.
- **pip, Poetry and the npm family judge a package by the public registry only when it is known to
  come from there.** Any other package has an unknown age, and `upgrade` and `fix` leave it alone.
  pip and Yarn Berry locks do not record where a package came from, so there this covers every
  package that a configured index or registry serves, a mirror included.
- **`outdated` shows a locked version its registry does not list as `unknown age`** instead of up to
  date.
- **An npm copy that another package ships inside its own archive is no longer listed.** It is as old as
  that package and moves with it.
- **Deno `upgrade` and `fix` keep the subpath and range of an import** and move every import of a
  package together. They used to write `scheme:name@version` over the first one. An import of an
  exact version, such as earlier runs left behind, is now held: write its range again to let it move.
- **A `deno.lock` in the format of Deno 1 is `lockfile_unreadable`** instead of passing `check` as a
  lock without packages.
- **An npm package that Deno locks with its peers is read under its own name.**
- **Yarn 4 projects without `npmScopes` are matched against security advisories.** Yarn prints no JSON
  for them, which cooldown took for an unknown registry.
- **A version written with fewer digits than its release is known,** such as `setuptools>=61`, which PyPI
  lists as `61.0.0`. uv `upgrade` now raises such a build requirement.
- **pip pins in files that `requirements.txt` includes with `-r` are read,** and `upgrade` and `fix`
  move a pin in the file that holds it. A file that `-r` names and that is missing is an error.
- **A package that `requirements.txt` pins at one version per Python version moves pin by pin.** The
  last target used to be written into every pin of the package, past a major that was held.
- **Poetry upgrades keep the declaration as written: its source, extras, markers and comments, and a
  range that admits the new version.** Packages in groups and extras move too, a constraint such as
  `<3`, `1.*` or `!=1.5` holds without `--rewrite`, and an exact version is reported as `pinned`.
  Earlier versions replaced the declaration with an exact version, so loosen those to have them moved
  again.
- **Poetry `upgrade` and `fix` need Poetry 2.0 or newer and install nothing without `--build`.**

## v0.1.6

- **Cargo upgrades no longer hold a dependency upgrade that moves a transitive crate the same run
  also planned to advance,** such as `clap` 4.6 needing `clap_lex` 1 while `clap_lex` 0.7 was
  advancing; one run now lands what used to take a second.

## v0.1.5

- **npm, Yarn and Bun upgrades no longer keep a change as landed after a later change in the same
  run moved it off its target;** the later change is held instead, naming the package it would
  have moved, and leaves no manifest edit.
- **Bun upgrades no longer install packages while trying each change,** so a change cooldown rolls
  back leaves nothing installed in `node_modules`, and no lifecycle script runs during the trial,
  as with npm and pnpm. `--build` still installs the settled lock.
- **Bun upgrades judge a workspace member that also declares a package as a peer on the member's
  own copy,** so a newer copy elsewhere no longer rolls back a change that landed, and a copy at
  the target elsewhere no longer passes a change that missed it.
- **Bun upgrades land the planned version when a newer release satisfies the range,** such as the
  newest release before a `--freeze` cutoff, instead of rolling the change back because Bun
  resolved the newer one. A range that already admits the planned version stays as it is.
- **A Bun workspace member whose name another member or a root dependency also uses no longer
  hides every other member's dependencies,** which cooldown now still attributes, reports and
  upgrades per member; only the names that member declares lose their attribution.
- **Bun upgrades no longer roll back a change as unlanded, or land one on a guess, when the
  `bun.lock` says no member owns its package;** such a change is reported `not_eligible`.
- **Bun upgrades move the dependencies of a single package locked in a `bun.lock` of
  `lockfileVersion` 0,** which Bun's first text-lock releases wrote; in a workspace locked that way,
  every change is reported `not_eligible` until a current `bun install --lockfile-only` rewrites the
  lock.
- **`explain` shows the locked version of a Bun member's declaration again when another member
  that cooldown cannot attribute declares the same package.**
- **cooldown pauses every request to a registry that answers 429 and keeps retrying a refused
  request for up to 2 minutes,** instead of failing after three quick retries per request.
  `--retry-for` (or `COOLDOWN_RETRY_FOR`) sets how long; `0` gives up at the first refusal.

## v0.1.4

- **pnpm upgrades no longer leave a held package's new range in `package.json` when the same run
  applies another change,** such as a package a workspace `overrides` entry keeps back, and its
  row says where pnpm left it instead of blaming another package's requirement.
- **pnpm upgrades hold a package whose `patchedDependencies` entry the upgrade would leave unused
  after one extra resolve,** when pnpm's error names it alone and the rest of the batch resolves,
  instead of narrowing the batch down to it one resolve at a time; the held row shows pnpm's error.
- **pnpm upgrades no longer add nested projects or local packages to the lock of a project
  without `pnpm-workspace.yaml`.**

## v0.1.3

- **pnpm upgrades no longer fail on a directory link out of the repository in a tree cooldown
  can rule out from the `pnpm-workspace.yaml` patterns,** such as a Cargo `target/` or a
  virtualenv, and no longer walk such trees.
  A workspace that declares a local path dependency or runs pnpmfile hooks still copies the whole
  tree.
- **pnpm upgrades no longer add nested projects to the lock of a project without
  `pnpm-workspace.yaml`** unless it declares a local path dependency.

## v0.1.2

- **cooldown runs on a stack of its own instead of the platform's main-thread default,** whose
  1 MiB on Windows left a deep `upgrade` little headroom.
- **Cargo `fix` moves the requirers of a too-fresh crate down when they admit no matured release of
  it,** and so does the reconcile step of `upgrade`. Each moved requirer's row names the crate it
  made room for, as `madeRoomFor` in `--json`, whose `schemaVersion` is now `10`.
- **`fix` says why it holds a too-fresh pin.** The warning names the requirer whose requirement
  excludes the newest matured release `fix` could move to, or says the matured releases are yanked
  or ineligible, and no longer suggests baselining a version the baseline acknowledges.

## v0.1.1

- **Compact traces store each distinct evaluation once and keep a reference at every occurrence.**
- **Cargo upgrade retries resolver-held targets when policy isolation verifies their companions.**

## v0.1.0

- **Yarn Classic lock checks and exact landings also run on macOS with `sandbox-exec`.**
- **Terminal reports leave out the Used by column when only one workspace member is named.**
- **Breaking:** `upgrade` and `fix` list each package a run adds to or removes from a Cargo, pnpm
  or uv lock as an `added` or `removed` row instead of an `unpaired_move` warning. In `--json` such
  a row has a `null` `from` or `to`, and the new `summary.added` and `summary.removed` count them,
  so `schemaVersion` is now `9`.
- **The `check` terminal summary keeps the checked and violation totals and omits other zero counts.**
- **`upgrade`, `fix` and `outdated` warn that an advisory's fix is no longer locked only when the
  lock the run leaves holds the fixed release nowhere.** An `advisory_rollback` that cannot be
  checked against that lock says so instead of claiming the fix is gone.
- **`upgrade` and `fix` report a Cargo edge that a run rebinds onto a Git dependency, which they
  missed when the lock's dependency entry omits the Git commit, as Cargo writes it.**
- **In-place Cargo `upgrade` and `fix` report proven moves from every member inside the project.**
- **Breaking:** pnpm's age verification and joint updates publish only a successful lock from
  a private copy. Copies with pnpmfile hooks require pnpm 11.28.1 or later on 11.x, or 12.8 or
  later on 12.x.
- **Cargo's corrective edge policies flag binding changes whose entries match no single block.**
  These changes fail `--strict` under `preserve` and `canonicalize`.
- **`upgrade` and `fix` report a uv lock's moves, collateral ones included, where the lock proves
  them.**
- **pnpm transitive candidates are held when their original requirements cannot be traced.**
  A move that changes the dependent's lock record can still add or remove releases.
- **Breaking:** `--json` edge rows of `upgrade` and `fix` carry source labels such as `crates.io`
  and `registry:host#1` in `registry` and `edge.dependentSource` instead of URLs, so they no
  longer show a credential carried in a private registry's or Git remote's URL path. Each source
  is named by its kind and host, numbered `#1`, `#2` where two sources in one report share that
  label, and `edge.detail` and the terminal report name sources the same way.
- **`upgrade` and `fix` report a Cargo or pnpm lock's moves only where the lock proves them, from
  the version it had before the run to the one it is left at.** Other tools' locks keep only the
  planned changes cooldown verified and warn with `unpaired_move`; the `upgrade` docs describe
  security reasons, `preserve` and the current limits.
- **Maven and Gradle report a package whose release POM Central throttles or fails to serve as a
  `transient` error, instead of quietly treating that release as undated and planning an older one
  or nothing.** `outdated`, `upgrade` and `fix` report the error for that package, naming the POM
  and, when Central answered, its last HTTP status, and carry on with the others. A POM that gives
  no usable date, such as a missing or relocated one, still leaves only its own release
  `unknown_age`.
- **Yarn Classic projects with a workspace member whose only manifest is a `yarn.json` no longer
  read as if that member did not exist.** cooldown reports their members as undiscoverable, as for
  any workspace it cannot read, instead of crediting the member's dependencies to no member and
  landing changes without pinning it.
- **Yarn lock checks and landings decline when their resolve copy omits a workspace Yarn reads.**
- **Traces no longer record the registry tokens npm, pnpm and pip print in `config list`, and HTTP
  cache entries no longer record a URL's user information, such as a `GOPROXY` token.** That
  output is recorded by length and digest only. Cache entries written by earlier versions are no
  longer read, so each is fetched once more and an `--offline` run needs one online run after
  upgrading; `cooldown prune` removes them.
- **Maven and Gradle see every release on Central, including those its lagging search index
  lacks.** Versions now come from Central's `maven-metadata.xml` and each version's publish time
  from its own POM's `Last-Modified`, without the search index; a version with no usable POM date,
  such as a relocation, is `unknown_age`. `--offline` needs the metadata and each version's POM
  cached by an earlier online run.
- **A project file edited while `upgrade` or `fix` runs is no longer taken for cooldown's own and
  overwritten by a later rollback, unless it is a file a package-manager command may write and
  the edit lands while that command runs, in npm, pnpm, Yarn, Deno, Go, uv, Poetry, pip, SwiftPM,
  conda and Cargo projects.** A command's change counts as cooldown's only in the files that
  command may write, and only when it succeeds; a change to any other file, or one a failed command
  leaves, stops the run with a lock conflict and stays as it is. An edit to a file a command may
  write, made between cooldown's check before the command and its read after it, still counts as
  the command's. pnpm's lock verification and joint update still count every lock change as pnpm's,
  as before, and every Cargo command counts its change to `Cargo.lock` as Cargo's even when it
  fails. npm's lock-only relock no longer runs the project's lifecycle scripts
  (`--ignore-scripts`).
- **Yarn Classic's `check`, `upgrade` and `fix` now see workspace members whose manifest is a
  `yarn.json`.** Yarn Classic reads one where a member has no `package.json`, and cooldown's copy
  of the project left it out, so `check` could misjudge the lock and a landing resolved without
  that member.
- **`upgrade` reports a lock another project staled from the versions it held.** A package that
  refreshing the lock added no longer reads as downgraded and gets no row, and one the refresh
  moved gets one row from its old version.
- **`check` can now pass for Yarn Classic projects on Linux.** It lets Yarn Classic rewrite
  `yarn.lock` in a throwaway copy, as an `upgrade` landing does, and reports a lock Yarn would
  change as `stale_lock`, which `--allow-stale-lock` waives, instead of `lock_unknown`.
- **`check` can now pass for Deno projects.** It proves `deno.lock` current with
  `deno install --lockfile-only --frozen`, run with its cache outside the project, and reports a
  lock the configuration outgrew as `stale_lock`, which `--allow-stale-lock` waives, instead of
  `lock_unknown`.
- **`check` can now pass for Swift projects.** It proves `Package.resolved` current with
  `swift package resolve --force-resolved-versions`, run with its checkouts and caches outside the
  package, and reports pins the manifest outgrew as `stale_lock`, which `--allow-stale-lock`
  waives, instead of `lock_unknown`.
- **Traces no longer record credentials from registry URLs, Yarn's registry setting or
  `COOLDOWN_*` variables.** Registry requests are recorded without the URL's user information,
  such as a `GOPROXY` token, and Yarn's configuration queries and every `COOLDOWN_*` variable by
  length and digest only.
- **`check` can now pass for Hex projects.** It proves `mix.lock` current with Mix's own
  `deps.get --check-locked`, fetched in scratch directories so `deps/` and `_build/` stay as they
  were, and reports a lock the `mix.exs` outgrew as `stale_lock`, which `--allow-stale-lock`
  waives, instead of `lock_unknown`.
- **Hex umbrella apps' own dependencies are direct.** A dependency only an app under `apps/`
  declares is no longer reported as transitive, so `--transitive hide` keeps it.
- **`check` can now pass for Bundler projects.** It proves `Gemfile.lock` current with the
  comparison a frozen `bundle install` makes, without installing, and reports a lock the `Gemfile`
  outgrew as `stale_lock`, which `--allow-stale-lock` waives, instead of `lock_unknown`.
- **Hex `outdated`, `upgrade` and `fix` honour the requirements `mix.exs` declares.** A
  `~> 1.1.0` dependency moves to the newest matured 1.1.x instead of being planned past its range
  and held, an exact `"1.2.3"` reads as `pinned`, and a transitive its parent pins exactly moves
  together with that parent in one `fix` instead of reading as permanently held.
- **Bundler `outdated`, `upgrade` and `fix` honour the `Gemfile`'s exact pins and upper bounds.**
  A gem pinned `= 1.2.3` is reported `pin_held`, and one bounded `~> 1.8.0` moves to its newest
  matured 1.8.x instead of being held for a newer release outside the bound. Closes #207.
- **A move the resolve did not land at its planned target is no longer blamed on a requirement
  that caps it.** The row reads `resolver_conflict` with what the lock holds instead, such as
  `requested 4.1.0, resolved 4.1.2`, and `outdated` reports it blocked with the same detail. Deno
  rows read the same way.
- **A project file edited while `upgrade` or `fix` runs is no longer overwritten by a recovery
  that accepts no change, by a trial's rollback when the edit landed as the trial began, or by a
  Yarn Berry landing's lock write.** Each stops with a lock conflict and leaves the edit as it is.
- **Project detection never enters a package manager's fetched or built tree, gitignored or not**,
  such as Mix's `deps/` and `_build/`, `node_modules/`, a Go `vendor/` or Bundler's
  `vendor/bundle/`, so `upgrade` no longer rewrites a fetched dependency's own lock. Running a
  project command from inside one is a usage error.
- **A trace's evidence snapshots no longer record the values of the environment variables
  adapters read, such as `YARN_NPM_AUTH_TOKEN` or an index URL with a password in it.** Each one is
  recorded by name, length and SHA-256.
- **pixi `upgrade` and `fix` land exactly the planned versions, adopt no build uploaded after its
  cutoff, and change only `pixi.lock`.** A target that cannot be pinned from the top-level tables is
  held, `outdated` and `--dry-run` now work on pixi projects, and the workspace's `exclude-newer` is
  honoured.
- **On Linux, Yarn Classic `upgrade` and `fix` land exactly the planned versions, resolved in a
  scratch copy whose writes Landlock confines, and change only `yarn.lock` for a move within the
  declared range.** Elsewhere they hold Yarn Classic rows as `not_eligible`, and `--build` now runs
  `yarn install --frozen-lockfile`.
- **`upgrade` and `outdated` name the dependency that holds a transitive back.** When a
  dependency's requirement admits the locked version but not the newer one, such as bincode's
  `unty = "^0.0.4"`, the row reads `held: bincode requires unty ^0.0.4` and `outdated` shows it
  blocked by `bincode`, instead of quoting Cargo's refusal. Closes #198.
- **Bundler `upgrade` and `fix` land exactly the versions cooldown plans and no longer install
  gems.** They run `ruby` (`COOLDOWN_RUBY`) with a Bundler `>= 2.7.2, < 5`, exercised with 2.7.2,
  4.0.9, 4.0.10, 4.0.25 and 4.1.1, and refuse any other Bundler or a mirror configured for
  rubygems.org.
- **Bundler `outdated`, `upgrade` and `fix` no longer plan gems from a private, Git or path source**
  by the release ages of the same-named rubygems.org gem.
- **Hex `upgrade` and `fix` land exactly the versions cooldown plans, transitives included, and
  leave `deps/` and `_build/` alone.** They relock with `mix` (`COOLDOWN_MIX`) under Elixir
  `>= 1.15.6` and Hex `>= 2.5.2`, exercised with Elixir 1.20.0, 1.20.1 and 1.20.5 and Hex 2.5.2,
  2.6.0 and 2.7.0, and refuse an older release, one that lacks a function the relock calls, or a
  mirror standing in for hex.pm.
- **Hex dependencies declared under another app name are looked up under their Hex package**, such
  as `{:parsec, "~> 1.2", hex: :nimble_parsec}`.
- **Hex `outdated`, `upgrade` and `fix` no longer plan packages from a private organization or
  repository, Git or path source** by the release ages of the same-named hex.pm package.
- **Maven `upgrade` and `fix` land exactly the planned versions, verified with `mvn` in a scratch
  copy, and rewrite only the version text that owns them.** Properties, `dependencyManagement` and
  reactor modules are read as Maven reads them; plugin dependencies, comments and version ranges are
  no longer planned, and `--build` now runs `mvn package`.
- **Gradle `upgrade` and `fix` land exactly the planned versions, relocked in a scratch copy of the
  build, and publish only `gradle.lockfile`.** They run the build's `gradlew`, or `gradle`
  (`COOLDOWN_GRADLE`) when it ships none, hold a `fix` target below the version `build.gradle`
  declares, and refuse a project that resolves from a repository other than Maven Central or
  locks leniently; `--build` now runs the project's own `assemble`.

## v0.0.33

- **`upgrade` no longer reports a package it adds as downgraded.** A transitive that an upgrade
  pulled into the lock and then matured read as a downgrade from a version the lock never had,
  such as `regex-automata 0.4.19 → 0.4.14`; it now gets no row. Closes #189.
- **`check` gates Poetry projects.** `check` failed every Poetry project with `lock_unknown`, which
  `--allow-stale-lock` does not waive, because nothing proved a `poetry.lock` current. A stable
  Poetry 2.3 or newer now proves it with `poetry check --lock --no-plugins`, run offline with
  Poetry's cache outside the project, which stays byte for byte as it was: Poetry's warnings do not
  fail it, Poetry's refusal of a lock whose content hash no longer matches `pyproject.toml`, or of
  a missing lock, as its sole error beside nothing but warnings, is `stale_lock`, which
  `--allow-stale-lock` waives as before, and any other Poetry failure is `tool_failed`. Poetry's
  content hash covers the declarations, not the resolution, so a URL, git, or path origin, a
  package source other than PyPI, `project.dynamic`, a project plugin, an unsupported
  `lock-version`, a lock that lists no packages while `pyproject.toml` declares some, a lock whose
  generator did not hash `[dependency-groups]` as newer Poetry compares them, a manifest or lock
  changing during the check, a missing `pyproject.toml` at the project root, and an older or
  prerelease Poetry leave the lock `lock_unknown` instead, and a `poetry.lock` that is not TOML or
  lacks its `package` array is `lockfile_unreadable` rather than read as empty. Packages declared
  in a Poetry group, the legacy development table, an extra, or a PEP 735 dependency group are now
  direct dependencies rather than transitive ones, while `upgrade` and `fix`, whose `poetry add`
  writes to the main dependencies, hold any package the main dependencies do not declare as
  `not_eligible` instead of adding it there. `upgrade` and `fix` verify the lock they wrote
  the same way. A pip `requirements.txt` stays `lock_unknown`. Closes #180.
- **`check` gates Bun projects.** `check` failed every Bun project with `lock_unknown`, which
  `--allow-stale-lock` does not waive, because nothing proved a `bun.lock` current. A stable Bun
  1.4.5 or newer now proves it with `bun install --frozen-lockfile --dry-run --ignore-scripts`, run
  with Bun's cache and temporary files outside the project, which stays byte for byte as it was:
  Bun's refusal of a lock that has changes, as its sole error, is `stale_lock`, which
  `--allow-stale-lock` waives as before, and any other Bun failure is `tool_failed`. Bun's frozen
  check passes some edits it does not compare, so workspace members other than those the lock
  records, a member's version or declarations differing from the lock's, a workspace pattern
  other than a literal path or `dir/*`, a configuration that disables Bun's cache, an enclosing
  workspace, `trustedDependencies`, `patchedDependencies`, a local `file:` or `link:` dependency,
  and an older or prerelease Bun leave the lock `lock_unknown` instead. `upgrade` and `fix` verify
  the lock they wrote the same way, and the integration tests pin Bun 1.4.5 through `mise.toml`.
  Closes #179.
- **`check` gates npm projects.** `check` failed every npm project with `lock_unknown`, which
  `--allow-stale-lock` does not waive, because nothing proved a `package-lock.json` current. npm
  10.5.1 and newer now prove it with `npm ci --dry-run --ignore-scripts`, run with npm's cache and
  logs outside the project, which stays byte for byte as it was: npm's refusal of a lock out of
  sync with `package.json`, or of a missing lock, is `stale_lock`, which `--allow-stale-lock`
  waives as before, and any other npm failure is `tool_failed`. npm compares versions only, so a
  declaration whose source changed at the same version, an `overrides` entry naming an `npm:`
  alias, a URL, a git source, or a local path, an `npm-shrinkwrap.json`, an enclosing workspace or
  a configured `workspace` filter, and an npm older than 10.5.1 leave the lock `lock_unknown`
  instead. `upgrade` and `fix` verify the lock they wrote the same way. A `lockfileVersion` 1 lock,
  whose nested copies cooldown never read, is now refused with a message to re-lock with npm 7 or
  newer. The docs list which locks `check` can gate. Closes #177.
- **`outdated` and `explain` report what `upgrade --dry-run` does.** `outdated` verified its
  adoptable rows with a preview that was not `upgrade`'s own run, so the two disagreed: rayon
  1.7.0 read `blocked — would move directly declared rayon-core` although `upgrade --dry-run`
  lands it beside its `allow`-exempt companion, `outdated --major --transitive` blocked the seven
  moves of a rand 0.7.3 → 0.8 upgrade that `upgrade` applies, judged transitives as if they could
  cross a major, and kept showing a refused target when `upgrade` lands an older fallback. Each
  project's rows now come from what the `upgrade --dry-run` pass itself settled for each copy: a
  row is `adoptable` at the version `upgrade`'s own move of it lands, confirmed in the lock the
  pass leaves, including an in-line release beside a held major, and `blocked` with the pass's
  reason when it tried a move and held it or never moves the dependency on its own, even where
  another package's move carries it forward; a row the pass failed to settle carries that
  failure, and any other failure is a warning. `--transitive` still only picks the listed rows,
  Latest names the newest version under the run's own major setting, and `--offline` keeps the
  per-package verdicts with its warning.
  `explain` reads its verdict off the same pass over the project's whole plan, so it takes as
  long as `upgrade --dry-run` there. Closes #173.
- **`sync` warns when an environment variable keeps a tool from applying the window it wrote.**
  `sync` reported the native window `written` while a shell or CI job still overrode it, so a bare
  `uv lock` under `UV_EXCLUDE_NEWER="1 day"` admitted releases a 7-day sync was meant to hold back.
  uv now warns when `UV_EXCLUDE_NEWER` replaces the written `exclude-newer`, saying whether its
  cutoff is earlier or later where both read as a span or an RFC 3339 instant, and when
  `UV_CONFIG_FILE` or `UV_NO_CONFIG` keeps bare uv from reading the synced `uv.toml`. pnpm warns
  when its effective `minimumReleaseAge` differs from what `sync` wrote, as pnpm 11's
  `pnpm_config_minimum_release_age` variables make it, saying whether it is shorter or longer, when
  its effective `minimumReleaseAgeExclude` differs from the intended list, including one inherited
  where the workspace sets none, and when `minimumReleaseAgeStrict` is `false`. Cargo reads
  crates.io's own age only as `CARGO_REGISTRIES_crates-io_MIN_PUBLISH_AGE`, spelled with the
  registry's literal name and only once a config table names the registry; cooldown now reads that
  variable for the native policy it imports and the cargo commands it runs, and `sync` warns when
  it replaces the written age. cooldown also reads a Cargo age as Cargo does, with a month of
  30.436875 days rather than 30 and no surrounding whitespace. Closes #172.
- **`sync` writes a registry's window and floor where the native config governs that registry.**
  With `min-age = "14d"` and `[registry."crates.io"] floor = "30d"`, cooldown gated every crate for
  30 days, but `sync` left Cargo's `min-publish-age` at `"2 weeks"` and warned about nothing, so a
  bare `cargo update` admitted crates 14 to 29 days old. Every package of a tool carries one
  registry to cooldown's policy (`crates.io` for Cargo, `pypi` for uv, `npm` for pnpm and Yarn),
  so a rule for that registry now reaches the written default and uv's package windows, as well as
  the cutoffs cooldown passes to uv and pnpm, while its per-kind windows and exemption are reported
  like any other rule's. A rule for another registry gates none of the tool's packages and is not
  reported. Closes #169.
- **`sync` reports an exempt default window instead of leaving a stale cutoff unmentioned.**
  After a switch to `latest = true` or `min-age = "0d"`, the native configs kept the cutoff an
  earlier `sync` wrote, such as `exclude-newer = "7 days"` in `uv.toml` or pnpm's
  `minimumReleaseAge`, and `sync` reported them `unchanged` without a word, or for Cargo with a
  misleading reason. `sync` still leaves the setting as it is, since removing it can expose a broader
  cutoff configured elsewhere, but now reports for every tool that the exemption is not represented,
  and shows both spellings as `latest`. The catch-all spellings also agree: `[package."*"]
  min-age = "0d"` now keeps the bare `min-age` in the written default and goes to pnpm's exemption
  list like `[package."*"] latest = true` and `allow = ["*"]`, and for Cargo and uv all three are
  reported as an exemption the file does not carry. Closes #164.
- **Compact traces record each member list and policy resolution once.** A compact trace of a large
  monorepo repeated a Cargo dependency's member list, up to 41 KB, in every `evaluation`, and wrote
  the same `policy_resolved` record hundreds of times, so it decompressed to 4.3 GB. Each distinct
  member list is now a `member_set` record that an evaluation's `dependency.memberSet` names, and an
  identical `policy_resolved` record is written once; `--full-trace` still records both in full.
  The trace schema moves to version 5. Closes #159.
- **`sync` reports every spelling of a package exemption alike.** For uv and Cargo, whose one file
  has no place for a package's exemption, `[package."itoa"] min-age = "0d"` was reported as not
  represented, while its sugar `latest = true` and `allow = ["itoa"]` were silently dropped. All
  three now give the same warning, ``the cooldown exemption from `repo:cooldown.toml:package=itoa`
  is not represented in cargo's native config``, unless uv's package table carries the literal
  package. pnpm and Yarn, which write exemptions to their own lists, are unchanged. Closes #157.
- **A held Cargo dependency keeps the hold that decided it.** `zip 8.6.0 → 9.5.0` was reported as
  `would move directly declared zip 8.6.0 to 9.7.3`, although every attempt at the target was
  refused by the duplicate-line guard because the git dependency `gdown` keeps zip on 8.x. That
  message came from a per-change widen whose resolve bound zip past its target after Cargo refused
  to pin the target. Such an overshoot now ranks below every other reason for a held row but a
  joint attribution that missed the change's target, so the row names the guard and `gdown`, or,
  when only the per-change widen ran, Cargo's refusal naming `gdown`. The per-change widen also
  logs the violation it was refused for. Closes #156.
- **A cargo run a signal kills runs once more.** Cargo crashed with a segmentation fault right
  after printing an ordinary resolver conflict, ending an `upgrade` with `tool cargo failed with
  signal 11: …failed to select a version…`, which read as a resolver failure. A `--locked` read, or
  a resolve in cooldown's staged copy whose `Cargo.lock` is unchanged, now runs once more, and only
  a second crash fails; its error says cargo `was killed by signal 11 after printing` its output.
  Closes #158.
- **A Cargo dependency another crate pins exactly moves with the batch that drops that pin.** A
  project declaring `wasm-bindgen` and `wasm-bindgen-shared` at 0.2.104 never upgraded either:
  `wasm-bindgen-backend` 0.2.104 pins `wasm-bindgen-shared = "=0.2.104"`, so planning held
  `wasm-bindgen-shared` back, and `wasm-bindgen` 0.2.105, which drops the backend, was skipped as
  `would move directly declared wasm-bindgen-shared 0.2.104 to 0.2.105`. A direct dependency is
  now planned whatever a third-party `=` requirement says, and `upgrade`, `outdated` and `explain`
  leave it to Cargo's resolve whether the pin survives; here both crates move to 0.2.105 together.
  When the pin does survive, the dependency gets a `resolver_conflict` row naming it instead of no
  row, so `upgrade --strict` now fails on it. A workspace member's own exact pin still holds as
  `pin_held`. Closes #165.
- **A Cargo upgrade that a widened requirement resolves past its target lands at the target.**
  `bitflags 1.0.4 → 1.1.0` was skipped with ``failed to select a version for the requirement
  `bitflags = ">=0.9, <1.1"` (required by bridge v0.1.0)``, although it lands. Cargo refused to pin
  1.0.4 to 1.1.0 because `bridge` still binds 1.0.4, and the resolve of the widened requirement then
  moved `bridge` to 0.9.1 but bound the app to 1.3.2, past the target. The widen now pins the copy
  the change's own declaration binds back to its target before judging the step, in a lone widen
  and in a joint one alike. A target that still splits a declared crate stays held with that split.
  Closes #166.

## v0.0.32

- **A failed isolation trial no longer discards the candidates already verified.** When a batch
  that broke the upgrade policy was split to find its safe candidates and a later trial failed,
  for example because the package manager crashed, `upgrade` dropped the candidates earlier
  trials had verified and landed nothing. The failed trial is now reported once as a project
  error and leaves out only its own candidates, while the search goes on and the verified
  candidates still land. A trial whose rollback cannot restore the project still stops it.
  Closes #146.

- **`sync` keeps an exemption the lock still needs.** An exact `minimumReleaseAgeExclude` entry for a
  locked version cooldown does not admit, such as the one an `upgrade` writes for a pin pnpm already
  refused when its window was switched on, was pruned by the next `sync`, so bare pnpm refused the
  lock again until the pin matured. `sync` now removes an existing exact entry only when the lock no
  longer holds its version, or when the version cooldown admits is shown to be no longer young; a
  version it does not admit keeps its entry until `fix` or `upgrade` moves it. Closes #138.
- **A compact trace leaves out the npm package documents cooldown decoded.** These bodies made up
  most of a compact `upgrade --major --sync` trace of a large monorepo, which reached 170 MB
  compressed against the 100 MB budget. A decoded document is now recorded as an
  `artifact_summary` with its source, length and hash, which brings such a trace within the budget.
  A 404, error or malformed body keeps its bytes, every other registry is recorded as before, and
  `--full-trace` still records every body. The trace schema is now version 4. Closes #136.

- **`sync` fetches release metadata only for the pnpm packages its exemptions can depend on.**
  Before writing `minimumReleaseAgeExclude`, `sync` fetched every locked pnpm package: one large
  monorepo spent 73 seconds on 1737 packages before `upgrade --sync` started any project. Only a
  version cooldown may admit while it is younger than the written window can earn a new exact
  entry: one a shorter package rule, an `allow` or `latest` selector, the baseline or an advisory
  fix version admits. `sync` now fetches those, plus every package an existing exact entry names,
  and writes the same list. It still fetches every package when pnpm's effective window is stricter
  than the written one or cannot be read, when the window is no positive minute count, or when a
  pnpmfile may load. `sync` no longer repeats `check`'s yanked warnings for locked versions; run
  `check` or `outdated` for them. A package no exemption can depend on whose metadata cannot be
  read no longer freezes the exact entries as written. Closes #134.
- **pnpm no longer warns `unpaired_move` about requirements that did not move.** A dependent with
  two copies that both moved, such as `@babel/traverse` 7.29.12 → 7.29.13 and 8.0.10 → 8.1.0, kept
  one group of lock records binding several versions on each side, so a requirement still binding
  the same versions afterwards (`@jridgewell/gen-mapping` at 0.3.13 and 0.4.0-beta.0) was reported
  as moved "from 0.3.13, 0.4.0-beta.0 to 0.3.13, 0.4.0-beta.0". A requirement whose records bind
  the same versions before and after no longer warns; one whose versions changed still does. Its
  edges still credit no landing, since which old record continues as which new one stays unproven.
  Closes #135.
- **A batch fetches each npm package document once, whatever the number of locked copies.**
  `upgrade` revalidates every npm package document, and each locked copy of a package fetched it
  again: one large monorepo run asked for `semver` four times at once, once per copy, in each of
  its locked-release and candidate fetches. The npm, pnpm, Yarn and Bun adapters now read every
  version a batch needs from one fetch of the document, as a single fetch already serves every
  version of a package. A later batch fetches the document again, so nothing is reused beyond one
  fetch. The trace now records the status the server returned, as `networkStatus`, next to the
  cached copy's `status`, so a `304` revalidation no longer reads as a `200` download.
  Closes #133.
- **Cargo reuses command outcomes in nested workspaces again.** A nested project that
  path-depends on its parent workspace stages the manifests of the parent's
  `[workspace.dependencies]` packages only for the workspace's topology, without their target
  files. Every outcome reuse check then saw a target such a manifest names, like
  `[[bin]] path = "src/bin/…"` or `build = "build.rs"`, missing from the staged copy and treated it
  as lying outside, so a large nested workspace reran every Cargo command. A target the copy lacks
  now counts by where it would lie: nothing creates target sources in the copy, so it stays
  missing and the outcome stays reusable, while a missing target that would lie outside the copy
  still disqualifies reuse. The debug event names the path that failed the check. Closes #131.
- **A failed fallback trial no longer discards the upgrades already verified.** When a trial of
  older or in-line fallback targets failed, for example because Cargo printed a resolver conflict
  and then crashed, `upgrade` dropped every change the project had verified, reported each one as
  an error carrying that trial's message, and left the lock unchanged. The failure is now
  reported once as a project error, and it rejects only the alternatives that trial tried: the
  search goes on with its remaining trials, and the best set they verify still lands. The held
  candidates keep their own hold reasons. When the fallback targets cannot be looked up at all,
  the failure is reported the same way and the verified set still lands, so `outdated` treats
  that verification as incomplete instead of marking packages `blocked`. A trial whose rollback
  cannot restore the project still stops it. Closes #130.
- **The `upgrade` report says why a dependency did not move.** A direct dependency an authored
  exact pin held, such as `gpui = { package = "gpui-pre", version = "=0.3.9" }`, vanished from
  the report although `outdated` lists it as held. It is now a `pin_held` row naming the pin, the
  members declaring it and the target (`pinned to exactly 0.3.9 in app; loosen the requirement to
  adopt 0.3.11`), which never fails `--strict`. On Cargo, a transitive move refused over a node a
  workspace member pins exactly names that pin before Cargo's sentence (`held by the exact pin of
  gpui-pre = 0.3.9 in a workspace member; …`). A move Cargo resolved but that broke one of
  cooldown's own rules, such as resolving a direct dependency at a second incompatible line, now
  reports that rule's explanation instead of a later Cargo refusal of the same move, including
  when releasing a blocker resolved it and under `--fast`, where each dropped candidate names its
  own violation. A `restored` lock edge row shows the binding the lock kept in both From and To,
  with a reason naming the re-resolve's transient binding, instead of reading as a downgrade; its
  JSON is unchanged. Closes #126.
- **pnpm adopts a version a shorter package window admits, young transitives included.** With a
  14-day `min-age` and a 7-day rule for `next` and `@next/*`, `next@16.4.6` (10 days old) pins
  `@next/env@16.4.6` exactly, and the trial resolve failed with
  `ERR_PNPM_STRICT_MIN_RELEASE_AGE_REQUIRES_SAVE` because pnpm 11 turns `minimumReleaseAgeStrict`
  on with any `minimumReleaseAge`. Trial resolves now run with strictness off, cooldown's own gate
  judges every version the resolve picks, and each committed batch records an exact
  `minimumReleaseAgeExclude` entry in pnpm-workspace.yaml for every young version cooldown admits,
  transitives included, so a bare `pnpm install --frozen-lockfile` accepts the lock without a
  later `sync`. Only versions whose publish time comes from the registry the lock resolved them
  from are exempted, honoring pnpm's `registries` routing, against the window bare pnpm applies
  (its effective `minimumReleaseAge`, else pnpm 11's built-in day); `sync` exempts exact versions
  by the same rule against the window it writes, or a longer one pnpm applies on this machine,
  warns about each young one it cannot, keeps an existing exact exemption it cannot prove unneeded
  while the lock holds its version, and names any admitted version a setting above
  pnpm-workspace.yaml, such as an environment variable, still makes a bare pnpm refuse. A young
  transitive no rule admits holds the change as `transitive_in_cooldown`, naming it with its age
  and window. Before an upgrade trial or a `fix` round commits, while the lock holds a version
  that may be younger than pnpm's window, or a pnpmfile may set a window of its own, pnpm's own
  frozen verification judges the settled lock in the project under the persisted settings as part
  of that trial, so a lock it rewrites lands or rolls back with it. A version it refuses that the
  starting lock did not already have refused holds the change as `transitive_in_cooldown` in any
  transitive mode, the way a cooldown violation does, so the other candidates of an upgrade still
  land. A young pin pnpm already refuses in the starting lock, as once `sync` switches its window
  on, keeps an exact exemption while the lock holds it on pnpm's verdict alone, even from a mirror
  and past the 20 refusals pnpm lists at once, so the run still ends with a lock pnpm accepts. A
  scoped `sync --package` keeps the exemptions of the pins it did not select, and keeps every
  exact exemption as written when pnpm's registry configuration or window cannot be read; it
  writes a linked pnpm-workspace.yaml through the link. Under a pnpm that reads the list by first
  match (10.19 to 11.8), a rule it never reads, behind an earlier rule for the same package, is
  removed before stale exemptions are pruned, so pruning never activates it; any other pnpm keeps
  every rule that is not stale. A `minimumReleaseAgeExclude` list written as an indentless YAML
  sequence is rewritten without corrupting the keys after it, a list that already reads right is
  left alone, and a form cooldown cannot rewrite safely, such as a quoted key, is reported instead
  of corrupted, with the file left exactly as it was. An upgrade that finds a file edited between
  two of its batches stops with a lock conflict instead of later rolling back over the edit.
  Closes #129.

## v0.0.31

- **Cargo upgrades a family of crates that pin each other exactly.** Crates such as
  `wasm-bindgen`, `js-sys` and `web-sys`, or a snapshot-versioned framework like gpui and its
  `gpui-pre-*` sub-crates, require each other with `=x.y.z` and can only move together. A pin or
  joint resolve released only the crates Cargo's refusal named, so a locked member that still
  pinned the old version refused every attempt, and the planner kept a declared crate held when
  its exact requirers were undeclared crates that would follow the family anyway. A refusal that
  names a family member now releases the members pinning it, transitively, and the members they
  pin, but never a declared crate, a planned target or a dropped candidate. The planner counts an
  undeclared crate as moving when every crate pinning it moves. Authored `=` pins still hold.
  Closes #125.

## v0.0.30

- **`sync` reports the policy a native config cannot carry.** `sync` writes one default window
  into each tool's native config, and for uv the windows of packages a rule names exactly. Per-kind
  windows such as `major = "30d"`, glob package rules such as `[package."internal-*"]`, and for
  uv and Cargo the rules of a nested `cooldown.toml` or of a project rule that misses the
  repository root were dropped without a word, so a bare `pnpm install`, `uv lock` or
  `cargo update` could adopt a release cooldown's own gate rejects. Each such field is now a
  `config` warning naming the field, its file and its rule, as is a `freeze` whose binding `floor`
  is written in its place, with the date the written value stops matching. pnpm also warns when
  a freeze leaves `minimumReleaseAge` as it is, and rounds a partial minute up, so a 90-second
  window is written as 2 minutes, not 1. Cargo's own warning naming the packages with a window of
  their own is replaced by these warnings.

- **A held copy no longer holds back its sibling's move to the same target.** When two copies of
  one package were planned onto the same version, for example `seroval` 1.6.12 under `solid-js`
  and 1.7.1 under `@tanstack/router-core`, both onto 1.7.2, cooldown identified the two moves by
  their target alone. pnpm then dropped the landed copy's row so the held copy would not be
  credited with it, and with nothing else landed the run restored the lock, so the valid move
  waited for a later run. Cargo could credit a held copy with its sibling's landing the same way.
  A move is now identified by the version it starts from as well, so each copy is applied, held,
  verified, and reported on its own, and a lower-line retry can still land the held copy.
  A copy a retry leaves out, during recovery or the replay of verified candidates, counts as moved
  by the other upgrades only when every dependent of that copy moved; a partial move of it is an
  `unpaired_move` warning, and the copy stays held.

- **Cargo reads of a project's own files are no longer reused.** A `cargo metadata --locked` read
  was reused within a run while the manifests, lock and configuration stayed the same. In the
  project itself, Cargo also reads target files that this check missed, such as a removed
  `src/<name>.rs`, a deleted symlink target or a path dependency that gained a library, so a later
  read could return a stale graph or stale-lock refusal. Reads and replayed commands are now reused
  only in cooldown's private staged copies, and only while no Cargo configuration from outside the
  copy applies. `check` runs one more `cargo metadata` per Cargo project.

- **A rolled-back Go upgrade restores the workspace's `go.work`.** In a `go.work` workspace,
  `go get` raises the workspace's `go` directive when an upgrade needs a newer Go. When cooldown
  then rejected the trial, for example because it would move a commit pin, it restored `go.mod`
  and `go.sum` but left `go.work` raised. The workspace file `go env GOWORK` names, which may live
  above the module or anywhere `GOWORK` points, is now journaled and restored with the module's
  files. A run leases it for the whole project, so two cooldown runs on sibling modules never trial
  it at once, and `go` is bound to that file during the apply. A dry run refuses to write a
  workspace outside its throwaway copy. `go.work.sum` is not restored: every `go` command in
  workspace mode, cooldown's own reads included, adds checksums to it, so a rolled-back trial may
  leave verified checksums there.

- **Cargo upgrades run fewer `cargo metadata` reads and stop reparsing the same lock.** After a
  whole-graph resolve that leaves `Cargo.lock` as it was, the locked reads of the same files that
  follow, such as edge-policy enforcement and the final checks, now reuse its output instead of
  running Cargo again. A recently parsed lock text is reused instead of parsed again. Results are
  unchanged.

- **`upgrade --fast` trades optimality for speed.** A Cargo `upgrade --major` on a large workspace
  spent most of its time retrying held candidates at older versions that rarely landed, and
  dropping one culprit per full resolve when a joint widen broke the acceptance rule. `--fast`
  (config `fast = true` under `[global]` or `[upgrade]`) skips those older-version retries and
  drops every culprit of a resolve at once. Every landed version still passes the same gates, so
  fewer upgrades may land but never an unchecked one, and a `config` warning names the candidates
  that stayed held and the older versions not tried. `--no-fast` overrides the config. A run
  without the flag searches exactly as before.

- **pnpm advances each copy of a transitive package resolved at several versions.** A name with
  more than one copy in the graph was held as `multi_version_held` outright, so ordinary in-range
  updates such as `ansi-regex` 6.2.2 → 6.5.0 beside an unaffected 5.0.1 copy, or Babel helpers
  moving on both their 7 and 8 lines, never landed. Each copy now advances through override
  selectors that name the dependents binding it, so another copy of the name stays where it is,
  and a dependent moving in the same run takes the copy with it. A copy is still held when no
  selector reaches it alone, such as one required through an npm alias, and the row says why.

- **A resolver can no longer carry a package across its configured `max-major`.** Only planned
  targets were checked against the ceiling, so a version the resolver chose on its own could
  cross it as an ordinary collateral row. Examples are Go raising an indirect module from v0 to
  v1 and Cargo or npm adding a copy on a higher major. `upgrade` and `fix` now roll such a change
  back and hold the candidate that caused it as `max_major_held`, naming the capped package. A
  lock refresh that another project in the run forces, and that would cross the ceiling, fails
  its project instead. A version that was already above the ceiling before the run does not fail
  it.

- **Run traces are compressed and compact by default.** A large `upgrade --major` run could write a
  trace of more than 12 GB. Traces are now zstd-compressed on a background thread (`.jsonl.zst`,
  readable with `zstd -dc`), and by default each distinct release list is recorded once and
  referred to, rejected releases are summarized in their evaluation, and identical native command
  output is recorded once. On this repository, an `upgrade --major` trace shrinks from 280 MB to
  under 2 MB. `--full-trace` (or `COOLDOWN_FULL_TRACE`) records everything as it happens, still
  compressed. `cooldown prune` also removes the uncompressed traces of earlier versions.

- **The pnpm report credits a transitive upgrade only when its own copy moved.** A name can
  resolve to several copies, and the report judged each planned move by the name's newest copy.
  `inline-style-parser` 0.2.7 → 0.2.9 was reported applied while `style-to-object` 1.0.14 still
  resolved 0.2.7 and only a new copy used 0.2.9, and the real `seroval` 1.6.11 → 1.6.12 move of the
  copy `solid-js` binds was hidden behind the root's 1.7.4 → 1.7.5. Each move is now read from the
  lock's edges into the copy: a copy that advanced for only some dependents, or whose target copy
  was added for others, is held with a detail naming who moved and who stayed, and every copy's
  own move is its own row. A dependent's change the lock cannot pair is reported as a new
  `unpaired_move` warning, so `schemaVersion` is now `8`.

- **Cargo upgrades no longer rerun a command whose inputs are unchanged.** An upgrade often runs
  the same `cargo update` or `cargo metadata` again from byte-identical manifests and lock, for
  example when a later pass retries a pin, or when Cargo completed a pin that the upgrade then
  refused. cooldown now replays the earlier command's exit status, output and resulting
  `Cargo.lock`, and judges the replayed result against the current plan exactly as before, so the
  results are unchanged. Commands always run when an index-independent input could make them
  resolve differently, such as a positive publish age or offline mode. `--no-memo` and `--fresh`
  turn the replay off.

- **Go upgrades let an indirect module follow the upgrades that need it newer.** When a planned
  upgrade required a newer version of an `// indirect` module than the module's own planned
  target, for example `otel/sdk/metric` v1.19.0 needing `otel/metric` v1.19.0 while
  `otel/metric` was planned within v0, every joint resolve failed. Bisection then held whichever
  candidates it happened to split off. The indirect module's target is now dropped, so it moves
  to what its requirers need, and the upgrade lands. When `go` names a requirer that needs a
  direct module newer than planned, or a version whose `go.mod` declares another module path, that
  change alone is held with Go's explanation, and the rest is retried without bisecting.

- **A uv upgrade held by the project's own constraint names that constraint.** A package held
  by `[tool.uv] constraint-dependencies` or `override-dependencies`, such as `onnxruntime==1.31.0`,
  was reported as conflicting with whichever package happened to pull it in, even when that
  package admits the newer release. The held row and `outdated`'s blocked reason now name the
  constraint and `pyproject.toml`, as a pin or declared-bound hold. A hold nothing explains is no
  longer blamed on a package merely because it is the only one that depends on the candidate. An
  upgrade no longer raises a dependency's own requirement past such a constraint, which made the
  resolve fail, and an override now releases the pins and bounds it replaces, as it does in uv.

- **Go reports and plans only modules that `go.mod` requires.** A module that sits in the module
  graph without a requirement in a `go 1.17`+ `go.mod` builds no code, and `go mod tidy` drops any
  requirement an upgrade adds for it. Such modules were still listed by `outdated` and `check` and
  planned by `upgrade`. Each one was then reported as held by a ceiling Go does not have. They are
  now left out. In a `go.work` workspace, or with an older `go` directive, every module stays,
  because one `go.mod` may not list everything the build compiles there.

- **Go no longer plans a version whose `go.mod` declares another module path.** A version such as
  `github.com/google/cel-go` v0.32.0, which declares `cel.dev/cel-go`, can never land, so every
  upgrade containing it failed. Such versions are now skipped, and the newest version under the
  module's own path is planned instead.

- **Registry connections no longer trust distrusted intermediate certificates.** cooldown's TLS
  stack now uses `rustls-webpki` 0.103.16 and `webpki-root-certs` 1.0.11, which fix
  RUSTSEC-2026-0382 and RUSTSEC-2026-0383.

- **A pnpm upgrade of a declared package is no longer held by an undeclared copy of it.** When the
  graph also held a copy of the same name on another line, such as `globals` 16 under a dependency
  beside a declared `globals` 17, that copy's own planned move counted as a second target, so the
  declared in-range upgrade was held as a multi-version split. The declared copy now lands. The
  undeclared copy keeps its own row, and is reported applied when the update moved it to its
  target.

- **Go upgrades leave a module's commit pins in place.** A planned upgrade whose new version
  requires a newer commit of a module the project requires directly at a pseudo-version, such as
  `kustomize` raising a deliberately held `k8s.io/kube-openapi`, could move that pin and break the
  build. Such a candidate is now held, naming the pin and the commit it would have moved to. Modules
  an upgrade moves as a side effect are also reported as direct when the project requires them
  directly.

- **cooldown's `go` commands ignore flags saved with `go env -w`.** cooldown already ran `go`
  without an inherited `GOFLAGS`, but Go then applied a `GOFLAGS` saved in its configuration file
  instead. A saved `-mod=mod` could make a read such as `outdated` rewrite `go.sum`, and a saved
  editing flag could hide a requirement from cooldown.

- **Cargo's native `min-publish-age` is supported.** Cargo 1.100 stabilized publish-age filtering.
  cooldown now reads the crates.io age Cargo would apply to a project
  (`registries.crates-io.min-publish-age`, `registry.global-min-publish-age` or
  `CARGO_REGISTRY_GLOBAL_MIN_PUBLISH_AGE`) as its native cooldown window, below `cooldown.toml`
  and the command line. `cooldown sync` writes the repository window into the root
  `.cargo/config.toml` (or the `.cargo/config` Cargo reads instead), so a plain `cargo update`
  honors it too. cooldown's own cargo commands run without that age, so a stricter native age no
  longer makes Cargo refuse a version cooldown is pinning.

- **Cargo `upgrade` finishes on large workspaces.** On a workspace with a few hundred candidates,
  `upgrade --major` could run for more than twelve hours, because every lower-line fallback trial
  redid the whole cargo apply. A fallback trial now starts from the lock an earlier trial reached
  for the same changes, a joint widen that one candidate breaks is retried without it, a held
  candidate the cargo adapter shows would be refused again is not retried on its own, and repeated
  `cargo metadata --locked` reads of unchanged files are reused within a run. Attributing every
  transitive dependency to the members that reach it also no longer walks the whole graph once
  per dependency.

- **A cargo candidate that would split a declared crate is held on its own.** A step that left a
  crate the workspace declares on two incompatible lines failed the whole apply, which then
  bisected every candidate. Each step is now checked, so only that candidate is held, with the
  dependents that keep the old line named, and a step that the plan's other moves heal lands
  together with them.

- **Cargo upgrades plan an exact-pinned family after its requirer.** A family such as `wasmtime`'s
  internals, pinned `=` by a requirer that moves to another major, was planned to the newest
  release of its current line, which no lock could combine with the requirer's new major, so the
  whole family was held. A dependency whose every requirer leaves its line is now planned once
  those requirers have settled.

- **Run traces store repeated content once.** A trace captured every command's output and every
  resolver input file at each step, about 3 MB per cargo command on a large workspace. Identical
  content is now written once per run and referenced afterwards, in trace schema version 2.

## v0.0.29

- **uv candidates whose wheel tags changed get their upload times instead of `unknown_age`.**
  A candidate was dated only by the wheel tags the lock records for the locked version, so a
  release that retagged its wheels matched none of them and came out undated. That happens with
  an abi3 or `requires-python` floor bump such as pymupdf 2.0's move from `cp310-abi3` to
  `cp311-abi3`, a new manylinux or macOS baseline, or a move to or from pure-Python wheels.
  `upgrade` therefore never adopted such a release. A candidate that no longer offers every wheel
  tag the lock records is now dated by its newest file, which is never earlier than the files an
  environment would install. The locked version itself stays undated when its file list lacks one
  of its locked wheels, rather than borrowing an older file's upload time.

## v0.0.28

- **The HTTP cache no longer lands in the working directory when `HOME` is unset.** Without
  `XDG_CACHE_HOME` and `HOME`, as in a Windows PowerShell or cmd session, cooldown fell back to a
  relative `.cache/cooldown` and wrote its registry responses into the project it ran in. The
  cache now falls back to the platform's home directory, the user profile on Windows. A relative
  `XDG_CACHE_HOME` or `HOME` is ignored, and with no absolute home at all cooldown stops with an
  error naming the variables to set, rather than using a shared temp directory.

- **`upgrade` and `fix` land Yarn Berry targets exactly.** Every mutation of a Berry project was
  refused before running Yarn. Under Yarn 4, cooldown now has Yarn prove the lock current first,
  then lands each candidate in a throwaway copy of the project: a lock-only install with every
  declaration of the package pinned to the target, the declared ranges bound to the target's lock
  entry, and a second lock-only install, since Yarn otherwise keeps a range bound to its old copy
  or resolves it afresh to the newest release, and Yarn's offline immutable install proves the
  result current in the copy. Only `yarn.lock` is written back, once every input of the copy is
  unchanged in the project, so manifests, install state, and caches stay as they were, and a
  failed candidate is skipped `resolver_conflict` with Yarn's error and rolled back alone. From
  Yarn 4.10, each landing runs under an approval of exactly its target and under cooldown's window
  when that is stricter than Yarn's own age gate, so a new transitive the gate quarantines fails
  the candidate; from Yarn 4.17, a landing that newly resolves another release in a
  configured scope gated below the window fails too. Yarn's global folder, whose warm caches serve
  an `--offline` landing, is replaced by one in the copy when it lies inside any directory holding
  a `package.json`. A declaration that is no registry range admitting the target (an alias, a
  `patch:` or local source), a member declaring the package at several ranges, and a range
  shared with another copy or with a member the run excludes hold the candidate `not_eligible`.
  `--build` runs `yarn install --immutable`, and `outdated` verifies a Berry project's adoptable
  rows against the landing as for the other managers. A Berry project run by Yarn 2 or 3 is
  still refused by `upgrade` and `fix`.

- **The config cascade collects every layer when the root and a project are spelled
  differently.** The walk from a project directory up to the repository root compared raw paths,
  so a root reached through a symlinked checkout, a `$HOME` fallback, or a Windows verbatim or 8.3
  spelling was not recognized as the project's ancestor. The walk then skipped every intermediate
  `cooldown.toml`, read the root file a second time as a nested layer, which a root file with
  `exclude-folders` turned into an error, or, for a root spelled through `..`, climbed past the root
  and applied config files above it. The walk now compares canonical paths, so each layer between
  the root and the project applies exactly once and nothing above the root is read. A project
  directory that does not resolve gets the root layer alone. The `$HOME` fallback root is itself
  canonical, so the Cargo recovery probe under `--dir` also stops at the same root whichever way
  `HOME` is spelled.

- **`check` verifies a Yarn Berry lock with Yarn itself instead of failing closed.** `check`
  reported every Berry lock's currency as unknown, so no Berry project was ever evaluated. It now
  runs `yarn install --immutable` without builds, with Yarn 2.4 through 4, in a throwaway copy of
  every input Yarn reads: the lock, every `package.json` outside `node_modules`, `.git`, and
  `.yarn`, the `.yarnrc.yml` files from the project up to the home directory, `file:` folders
  whole with their permissions, and the manifests of `portal:` and `link:` targets. The run is
  offline for Yarn, Corepack, and git, and every folder Yarn writes goes into the copy, so the
  project stays byte for byte as it was. Only `YN0028`, the lockfile Yarn would modify, makes a
  lock stale, which `--allow-stale-lock` waives, and only reaching the fetch step makes it
  current. Anything else is `lock_unknown`, which nothing waives: a lock whose change needs
  registry metadata the offline run cannot fetch, a configuration the copy cannot reproduce
  faithfully (a configured plugin, an `exec:` dependency, a workspace pattern or local package
  that leaves the project, a symbolic link the copy would resolve elsewhere, injected environment
  files other than `.env.yarn`, another lockfile name, per-host network settings, hardened mode,
  or an rc file using `onConflict` at its top level or for a setting the copy must reproduce, so
  the `npmPreapprovedPackages` `sync` writes still verifies), an input that changes while the
  copy is written, or an unsupported Yarn. An input that changes after the verdict, before the
  dependencies are read, is a `lock_conflict`. A Berry row now keeps its advisory identity when every lock entry of the
  release was fetched from the configured registry by name, or from an archive URL on
  registry.npmjs.org, and `yarn config get` routes the package's scope to the public registry;
  npm's `.npmrc`, which Yarn Berry never reads, no longer vetoes it.

- **A Yarn Classic member owns the release a same-name alias declares.** Member attribution read
  every `npm:` selector as an alias of another package, so a declaration such as
  `"has-flag": "npm:has-flag@^4.0.0"` owned no copy, and the release read as transitive though the
  root-manifest reading counted it direct. A registry reference to the dependency's own name,
  `npm:` or `yarn:`, scoped or bare, now binds that registry release for its member like a plain
  range, even where a workspace package carries the name, which Yarn never links for such a
  reference. Its copy is direct for the member but not eligible for an edit, with a reason naming
  the reference, since cooldown never rewrites one, and an exact reference such as
  `npm:has-flag@4.0.0` pins and holds the copy and is protected by the exact-pin guard, as in Yarn
  Berry. A `yarn:` alias of another package is now read as an alias too, rather than as a source of
  its own under the declared name.

- **Config layer tokens name repository files relative to the repository root.** A layer's
  origin token, as in `config`'s `layers`, `source`, and `generatedMembers.origin`, `explain`'s
  step `layer` and `decidedBy`, and every row's window `source` and `clampedBy`, spelled a
  `cooldown.toml` or `--config` file as `repo:<absolute path>` or `config:<absolute path>`, so the
  output differed between machines and between Windows and Unix. A file inside the repository is
  now `repo:cooldown.toml`, `repo:apps/web/cooldown.toml`, or `config:ci/cooldown.toml`,
  `/`-separated on every platform; a symlinked config file is named where the link sits. A file
  outside the repository, such as a `--config` file elsewhere, keeps its absolute path, and the
  global config stays `global`. The tokens were documented as stable, so this is a format change:
  a consumer that matched the absolute spelling must match the relative one. The JSON schema and
  `schemaVersion` are unchanged, since every field remains a string.

- **`sync` writes Yarn Berry's native age gate.** A Berry project reported `unsupported`, so a bare
  `yarn add` or `yarn up` ignored the cooldown window. `sync` now writes the default window into
  the project's `.yarnrc.yml` as `npmMinimalAgeGate`, in whole minutes rounded up, and the
  selectors and young locked versions cooldown exempts as `npmPreapprovedPackages`, written with
  `onConflict: reset` because Yarn adds up the lists of every rc file it reads. Only selectors
  Yarn matches no more widely than cooldown are written, and a leading `*`, which Yarn stops at a
  scope's `/`, is reported as narrower. From Yarn 4.17, where every configured scope has a gate of
  its own that defaults to one day, `sync` sets the gate of each scope entry in the project's file
  and warns about a scope configured elsewhere whose gate differs, without ever adding a scope
  entry, which would reroute it. A project whose Yarn predates 4.10.0, which would refuse the
  settings, is left `unsupported`, and one that declares Yarn 4.10.0 or later while an older Yarn
  runs there is refused. The rc file keeps its other lines and comments and is replaced atomically, and an
  rc file sync cannot edit without changing another setting is refused untouched. Atomic
  replacements now start owner-only on Unix when the file they replace has permissions of its
  own, so a private file's contents, such as a registry token in `.yarnrc.yml`, are never readable
  through the temporary file.

- **The pnpm integration tests no longer share pnpm's metadata cache.** Up to four of them run
  at once, and concurrent pnpm processes writing one per-user cache entry could leave it
  unreadable, so every later test resolving that package failed with
  `ERR_PNPM_CACHE_MISSING_AFTER_304` through all of its retries. Each test fixture now gives the
  pnpm it runs, and the pnpm cooldown starts for it, a private cache and store through
  `pnpm_config_cache_dir` and `pnpm_config_store_dir`. So that a fixture need not fetch every
  package's metadata again, a pnpm fixture's cache starts as hard links into a pool of the
  entries earlier fixtures finished; pnpm replaces an entry by renaming a new file over it, so no
  fixture writes another's copy, and the pool takes only entries that parse, so a damaged entry
  stays with the fixture that wrote it.

- **`--allow-stale-lock` waives only pnpm's own stale-lock refusal.** Every nonzero exit of
  pnpm's frozen lock verification counted as a stale lock, so `--allow-stale-lock` also waived a
  registry or network failure, an authentication error, an invalid `.npmrc` or
  `pnpm-workspace.yaml`, an unsupported flag, or a corrupted store, and `check` then evaluated a
  lock pnpm never confirmed and passed with a stale-lock warning. cooldown now reads the error
  code pnpm 9, 10, and 11 print: only `ERR_PNPM_OUTDATED_LOCKFILE`,
  `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`, `ERR_PNPM_NO_LOCKFILE`, and
  `ERR_PNPM_FROZEN_LOCKFILE_WITH_OUTDATED_LOCKFILE`, alone and from a run that was not
  interrupted, are a stale lock. Any other failure is a `tool_failed` error that no flag waives,
  and a mutating command that hits one after its apply reports the lock's status as unknown rather
  than stale. The verification pins pnpm's reporter, log level, and JSON output, so a `reporter`,
  `loglevel`, `json`, or `parseable` setting cannot hide the code.

- **Reported paths are relative and `/`-separated instead of absolute.** A diagnostic about a
  project's lock or manifest from `check`, `outdated`, `upgrade`, or `fix`, such as `lock_unknown`,
  `stale_lock`, or `lockfile_unreadable`, named the manifest by its absolute path, so a JSON
  report leaked the checkout's location and differed between machines and between Windows and
  Unix. Its `path` is now relative to the project root (`package.json`, `Cargo.toml`), as the
  adapters' own diagnostics already were, beside the scan-relative `project`. A `sync` row's
  `path` is relative to the directory its `project` names, `baseline` reports its file as
  `.cooldown-baseline.toml`, and a `recover` warning's `path` is relative to the repository root,
  or left out for an artifact outside it, such as one in a linked worktree's shared Git directory.
  A `recover` row's `project` is `/`-separated on Windows as well.

- **Yarn Classic aliases report the package they install.** The Classic lock's rows split each
  entry key at commas and took the package name up to the last `@`, so an `npm:` alias such as
  `isnum@npm:is-number@^6.0.0` became a phantom registry package `isnum@npm:is-number` that was
  evaluated and reported while its real target never was, and a quoted key holding a comma, such
  as a `file:` directory named `dir,other@1.0.0`, gave a phantom `other`. The rows are now read
  through the same port of Yarn's lockfile grammar as member attribution, so an `npm:` or `yarn:`
  alias is the target's release under the target's own name, with its `resolved` origin, its
  advisory identity, and no member's ownership. A release only aliases install is no longer a
  declaration's copy or a landing's evidence, unless a registry selector of its own name resolves
  it from a registry tarball. A `yarn.lock` Yarn's own reader refuses, such as one holding merge
  conflicts or a newer lockfile version, is now an unreadable lock instead of being listed line by
  line.
- **Yarn Berry workspace members are attributed through the lock's own workspace entries.** A
  Berry run credited nothing per member: the rows followed the root `package.json`, so a
  dependency only a member declares read as transitive, and the run warned about it. A Berry lock
  records every workspace Yarn installed with the dependencies its manifest declared, so cooldown
  now takes the members from the lock and credits each one the registry release its own current
  declaration of a name resolves to, through an `npm:` range, a same-name `npm:` alias, or Yarn's
  builtin `typescript`, `fsevents`, and `resolve` patches, never a copy that merely satisfies the
  range. A row is direct exactly when some member owns it, `exclude-folders` drops the rows only an
  excluded member owns, and an exact pin, `npm:4.1.0` and `npm:chalk@4.1.0` spellings included,
  holds the copy it binds. A declaration whose binding cooldown cannot prove leaves its whole name
  unattributed, every copy direct for no member and named in a warning with the reason: a name the
  root `resolutions` can rewrite, a `catalog:` or `patch:` reference, a name declared at different
  ranges across one manifest's install fields, a declaration the lock records under another range
  or not at all, a member the lock does not list, and, in a lock of version 6 or older, a bare
  range unless every `.yarnrc.yml` Yarn reads and `YARN_DEFAULT_PROTOCOL` leave `defaultProtocol`
  at `npm:`. A configured Yarn plugin, in any `.yarnrc.yml` or `YARN_PLUGINS`, can rewrite any
  declaration, so it turns attribution off with a warning. The attribution reads the lock through
  the manifests and configuration as they are now, so a lock stale against them can be
  misattributed; it does not reproduce the bindings Yarn last installed.
- **Yarn Classic workspace pins are protected from a sibling's resolve.** A Classic `yarn.lock`
  records no workspace member, so cooldown attributed nothing per member: every locked copy of a
  name the root manifest declares was a direct dependency without members, and the guard that
  refuses a resolve moving a manifest's exact pin protected no Yarn pin at all. cooldown now
  discovers the members from the root `workspaces` field the way Yarn 1 does, in either field
  shape with `*`, `?`, and `**` globs, a private root, and named, versioned members, and credits
  each member the lock entry its own selector names, looked up as an exact `yarn.lock` key, never
  a copy that merely satisfies the range. That selector is the one Yarn's manifest normalization
  keeps when a name sits in several fields, so a `devDependencies` pin beside a `dependencies`
  caret is judged at the caret's copy, and two members pinning different versions each own their
  own. A landing that moves such a pin in any member, an excluded one or one the plan does not
  name included, is rolled back alone as a resolver conflict naming the pin, a selector cooldown
  rewrote is read under its replacement, and a change lands only where every declaring member's
  own entry reached the target, judged against the members and manifests captured before the
  first trial. A copy whose selector binds it through a git, URL, `file:`, or `link:` source, a
  name the root `resolutions` can rewrite, a workspace package's own name, or a `resolved` URL
  that is no registry tarball stays the member's direct dependency, but no manifest edit is proven
  to move it, so `upgrade` holds it `not_eligible` with the member and the reason, and no pin is
  judged through it. An alias, a descriptor the lock records ambiguously or not at all, and an
  entry whose `version`, `name`, or `resolved` is no string bind no copy. A workspace whose members cannot all
  be discovered, such as one with a brace glob or a symbolic link on the way, and a lock Yarn's
  own reader refuses keep the root-manifest reading, and `check`, `outdated`, and `upgrade` now
  warn that its member attribution and pin protection are lost.

- **npm credits each locked copy only to the members whose own lookup reaches it.**
  `package-lock.json` records a workspace member's declarations as ranges, and cooldown credited
  every locked version of a declared name to each member declaring it. A copy another dependency
  nests, such as `strip-ansi`'s own `ansi-regex@5.0.0` beside the root's `ansi-regex: "^4.1.0"`,
  therefore became the root's direct dependency, and `upgrade` without `--major` planned its 5.x
  patch against the root, rewriting `^4.1.0` to `^5.0.1`. cooldown now resolves each declaration
  through the lock's install tree from the member's own directory, as Node does, so a member owns
  only the copy its lookup reaches, hoisted or nested in its own `node_modules`. Every other copy
  of the name is transitive, with no member, bound, or pin, and an alias's release stays unowned
  even beside a genuine nested copy. Pins and declared bounds follow the same copy: an exact pin
  holds its own copy whatever range binds another one, and never pins an unrelated nested copy.
  A dependency a member installs from git or from a local or remote tarball stays that member's
  direct dependency, so reports, `check`, exclusions, and the peer gate treat it as before, but it
  takes no pin or bound and `upgrade` and `fix` skip it as not eligible, since npm's exact pin
  would replace its source with a registry release; a remote tarball is recognized by the URL its
  declaration names, and an alias installing a registry release of the same version no longer
  hides such a copy. A linked workspace package owns no registry copy of its name, even when
  another dependency nests one at the same version. The per-package apply of npm, Yarn, and Bun
  now skips any transitive candidate as not eligible before reading a manifest, instead of falling
  back to the root's declaration of the same name. A lockfile v1, which records no install tree,
  keeps its root-manifest reading.

- **A cargo upgrade no longer moves a crate the workspace declares as a side effect of another
  pin.** A precise pin lets cargo float the target's dependencies to the newest versions their
  requirements admit, so pinning `pest_derive` could carry the planned `pest` past its target to a
  release younger than the cooldown, and the re-pin back down then dragged the directly declared
  `psm` along. Every lock-changing step of a cargo apply (each precise pin, its unlocking retry,
  seeded and atomic resolves, widening, and projection follows) is now judged against the lock it
  started from: a node an authored package declares keeps its exact version unless a planned
  change moves that very node, a planned target already reached stays reached, and a planned crate
  still at its original version either stays or lands on its target. A path package the upgraded
  graph no longer reaches, such as an obsolete `[patch]` shim, takes its declarations with it. A step that breaks this is rolled back, manifest
  edits included, and its candidate is held with the move it would have made. A pin that carries
  its own crate past the target, as one into a widened major does, is re-pinned to the target
  before it is judged. Declarations are matched by exact version, so a workspace that declares
  `syn` 1 still lets a transitive `syn` 2 move, a plan for one member's `foo` 1 cannot unify
  another member's declared `foo` 2.0.0 onto its target, and a collateral row for a declared crate
  is now reported as direct.

- **Which `allow` entry is reported as the source no longer depends on list order.** When several
  `allow` entries matched one package, cooldown named the last matching entry of the highest layer,
  so `allow = ["@corp/ui", "@corp/*"]` reported `@corp/*` for `@corp/ui` while the reversed list
  reported `@corp/ui`. The reported entry is now the highest-ranked match under the ordering
  `min-age` uses: the highest layer, then the more specific selector, then the narrower pattern,
  with the first entry winning a tie. The decision is unchanged, since every matching entry still
  applies; only the source that `explain` and `minAgeSource` name can differ.

- **pnpm's stale-lock check reads specifiers as npm does, so a floated exact pin is caught.**
  After a resolve, cooldown checks each `pnpm-lock.yaml` importer's version against its recorded
  specifier, but it parsed the specifier as a Rust semver requirement. A bare `6.0.0` read as
  `^6.0.0`, and a `v6.0.0`, `=v6.0.0`, or `= v6.0.0` pin was not read at all, so a resolve that
  floated an exact pin to `6.1.0` passed unnoticed. The check now uses the npm-family matcher and
  reports only a version the specifier provably excludes, `||` unions and comparator sets
  included. A newly floated pin now sends the round through the override repair, and fails it as
  a stale lock when the repair leaves the pin floated. A range cooldown cannot read, such as
  `^v6.0.0`, `>=v6`, `v6.x`, or a hyphen range, is still never reported, and a mismatch the lock
  already carried before the resolve, such as an override, stays grandfathered. The npm-family
  matcher itself now judges a prerelease beside a partial as node-semver does, so
  `1.x >=1.2.3-beta.1` admits `1.2.3-beta.2`, while `^1 >=1.0.0-alpha` still rejects
  `1.0.0-beta`, and it drops a `>=0.0.0` floor, so `^0.0 >=0.0.0-alpha` admits `0.0.0-beta`.

- **An npm alias in a lockfile v1 is read as its target, not as a version of the alias name.**
  A v1 `package-lock.json` records `"foo": "npm:other@2.0.0"` as an entry `foo` at version
  `npm:other@2.0.0`, which cooldown took verbatim, so the alias target never reached evaluation.
  cooldown now reads such an entry as `other@2.0.0` with its `resolved` origin, scoped targets
  included, and skips a `file:`, git, or tarball entry, which names no registry release. A
  release only an alias installs is never direct and takes no declared bound from the root's own
  `other` declaration, unless a genuine registry copy of the same release sits under `other`
  itself. `upgrade` and `fix` skip such a release as not eligible instead of rewriting that
  unrelated declaration, and, for any npm lock version, an alias's release no longer proves or
  hides the landing of a move of the genuine `other`.

- **A git-sourced Bun package no longer reads as a registry package that does not exist.**
  cooldown split each `bun.lock` identity at its last `@`, so `pkg@git+ssh://git@github.com/…`
  became a package named `pkg@git+ssh://git` at a version with no `:`, which the non-registry
  check let through. It now splits at the first `@` after an optional scope and keeps only
  registry identities, so git, tarball, `file:`, `link:`, and `workspace:` sources are dropped.

- **Bun workspace members are attributed their own copies, and their exact pins are protected.**
  cooldown read a `bun.lock` without its workspace members, so every dependency was the root
  manifest's, a member's own declaration was not upgradeable, and an exact pin in a member
  manifest was not checked after a sibling candidate's `bun install`. cooldown now reads each
  member's declarations from the lock's `workspaces` and binds them through the package keys the
  way Bun's own loader does: `<member-name>/<dependency>` first, then the root key. `outdated`
  and `upgrade` show and land each member's own copy, `exclude` applies to Bun members, a package
  every declaration pins exactly is held at planning (`pinned`), and a candidate whose install
  moves any member's exact pin, an excluded member's included, is rolled back as
  `resolver_conflict` naming the pin while the rest of the batch lands. This covers text lock
  versions 1 to 3; a version 0 lock and a member whose name a root dependency also carries stay
  unattributed and unprotected as before. A dependency a member also declares in
  `peerDependencies`, which Bun binds by version rather than by key, stays direct for that member
  but its pin is not protected and its landing is judged by the name's newest copy. The binary
  `bun.lockb` is still not read. Yarn locks still record no per-member
  resolution, so their exact pins are judged only before the install.

- **A Yarn Berry `yarn.lock` is read for its registry releases instead of as an empty graph.**
  cooldown read only Yarn Classic (v1) lockfiles. A Berry (v2+) lock, which opens with a
  `__metadata:` entry, matched none of the Classic grammar, so `outdated` reported nothing and
  `upgrade` found nothing to do on a project it never read. cooldown now reads the lock Yarn 2
  through 4.18 writes, lockfile versions 4 to 6 and 8 to 10, and evaluates every npm release it
  resolves, so `outdated` and `explain` cover a Berry project. An npm alias is read as
  its target's release, which no declaration of the target's name claims unless a descriptor of
  that name resolves to it too, a patched package's own npm release is read like any other, and
  workspaces and `link:`, `portal:`, `file:`, `patch:`, `exec:`, git, and tarball URL entries are
  left out, whatever version, checksum, or link type they record. A malformed lock, a descriptor
  bound to two different packages, and a lockfile version no released Yarn wrote, such as the 7
  of Yarn 4's release candidates, are reported as `lockfile_unreadable`, never read as a smaller
  graph. cooldown also no longer runs a Yarn Berry executable on a Classic lock, which its first install would migrate to
  the Berry format: before running Yarn on a Classic lock it checks the root `packageManager` and
  the version `yarn --version` reports in the project, through any `yarnPath` or Corepack, and
  refuses a Berry Yarn with what to do instead. Every Yarn run turns Corepack's auto-pin off, so
  neither that probe nor an install writes a `packageManager` field into the root manifest, and a
  lock that changed between the Classic and Berry formats after cooldown read it stops the run as
  a lock conflict before Yarn writes anything, leaving the files as they are.
- **The `excluded_moved` warning no longer credits pnpm for a move cooldown's repair makes.** The
  warning for an excluded workspace member whose copy moved under an unchanged declaration said
  pnpm's update re-resolves the package in every importer whatever the filter, and that the copy
  went to the newest version its range admits. Against pnpm 11.8.0 a filtered update left the
  excluded copy in place; the move observed came from cooldown's override repair, which runs when
  pnpm's native release-age gate rejects the starting lock or the targeted update leaves the lock
  inconsistent. The repair re-resolves the whole workspace under temporary overrides for the
  planned targets, so it lands the planned target, which can be older than the newest version the
  range admits. The warning now states only what happened (`the resolve moved chalk in pkgs/a
  (4.1.0 → 4.1.2) within the range that excluded importer declares; its manifest was not
  touched`), and says the move stayed in range only when cooldown can prove it: under a
  declaration it cannot judge, such as a hyphen range, the warning makes no range claim. The
  `upgrade` docs describe the repair. The kind, the package it carries, and when it fires are
  unchanged, and an excluded member's exact manifest pin is still refused rather than moved.

- **A literal package rule beats a glob in the same config file, whatever the table order.**
  Two matching `[package."…"]` rules of one layer used to tie, and the tie went to whichever
  pattern sorted first as text, so with `[package."@corp/*"] latest = true` beside
  `[package."@corp/ui"] min-age = "30d"`, `@corp/ui` resolved to `latest` because `*` sorts before
  `u`. Equally specific package and project rules are now ranked by their pattern: a literal beats
  every glob, a longer literal prefix beats a shorter one (`@corp/ui*` beats `@corp/*`, and beats
  `*-plugin` for `@corp/ui-plugin`), and only between equally long prefixes does the pattern that
  sorts first win. Layer authority and selector specificity still come first, and each window
  field and `max-major` is ranked on its own among the rules that set it. `@corp/ui` now waits its
  30 days. A policy with overlapping package or project globs can resolve to a different window or
  `max-major` ceiling than before, and pnpm `sync` can export or withhold a different set of
  `minimumReleaseAgeExclude` entries; run `cooldown explain <package>` to see which rule now wins.

- **npm attributes an aliased install to the package it actually installs.** An npm alias
  (`"foo": "npm:other@1.0.0"`, or an override to one) installs `other` at `node_modules/foo`, and
  `package-lock.json` records `name: "other"` there. cooldown read that entry as a release of
  `foo`: `outdated` and `upgrade` reported `foo` at `other`'s version, the pin guard judged an
  exact `foo` pin against `other`'s version, and the landing check could accept the alias's
  version as `foo` reaching its target. The entry is now reported as `other` (with its recorded
  origin) wherever cooldown lists or evaluates locked packages, and a lookup of `foo` that reaches
  the alias binds no version of `foo`: an exact `foo` pin is neither satisfied nor violated by it,
  it proves no landing and no peer hold or violation, and it still hides any farther copy of
  `foo` the way npm's own lookup does. A `foo` pin never makes `other` pinned, and the alias
  declaration is not rewritten when `other` moves. A version of `other` that only an alias
  installs is also never credited to a member's ordinary `other` declaration: with
  `"other": "^1.0.0"` beside `"foo": "npm:other@2.0.0"`, `upgrade` no longer plans the aliased 2.x
  copy as a direct move that rewrites `^1.0.0` across a major; a local or workspace package of
  the same name and version does not count as that release either. A workspace link is identified
  by its target, whose name npm omits when the directory implies it (`packages/@scope/other` is
  `@scope/other`), and a link whose target the lock does not fully record still hides any farther
  copy. Only npm lockfile v2/v3 changed; the v1
  format is unaffected.

- **npm and pnpm hold a `v`-prefixed exact pin like a bare one.** node-semver reads `v1.2.3`,
  `=v1.2.3` and `= v1.2.3` as the exact version `1.2.3`, but cooldown's planner read them as
  movable ranges: an Auto upgrade widened such a pin to `^target`, and since the pin guard refuses
  that move after the resolve, the run ended in a resolver conflict instead of the up-front
  `pin_held` skip a `1.2.3` pin gets. All three spellings are now exact pins everywhere cooldown
  plans and lands: lock pin detection, hidden install-field pins, range matching, and `--major`
  ceiling holds. Without `--rewrite` (or `fix --downgrade-pinned` for a downgrade) such a pin is
  held as `pin_held` with no resolver run; with it the pin is rewritten and stays exact, a bare
  `v1.2.3` becoming the bare target and an `=` spelling becoming `=target`, never a caret. A pin
  that already admits the target keeps its spelling. Only whole exact pins read the `v` prefix:
  ranges such as `^v1.2.3`, `>=v1` or `v1.x` keep their conservative handling.

- **pnpm `sync` writes a package-wide exemption only when cooldown exempts every release.** A
  `latest`/`allow` selector used to land in `minimumReleaseAgeExclude` whenever its own rule set
  `latest` or `allow`, so a plain `pnpm install` could adopt a brand-new major of `@corp/ui` that
  cooldown still holds back when `[min-age] major = "30d"` applies to it, or when a later layer,
  a `--min-age` flag, or another layer's `floor` overrides the exemption. A selector is now written
  only when the fully layered policy exempts the locked version and every major, minor and patch
  update of every package it matches; any other selector is withheld and reported as a
  `stricter_native` warning naming it, and when nothing else remains `sync` writes an explicit
  `minimumReleaseAgeExclude: []`. Packages can therefore lose a broad native exemption, including
  ones a withheld glob matches that are exempt on their own; the glob check is conservative and
  withholds a glob whenever a rule for one of its packages could set a window. The young locked
  versions cooldown admits, including `allow`-exempt ones, keep exact-version entries, so the
  current lock still installs; other releases of those packages wait for pnpm's own window.
  The default window `sync` writes (pnpm's `minimumReleaseAge`, uv's `exclude-newer`) no longer
  becomes `latest` because of a `[package."*"] latest = true` or `allow = ["*"]` rule; it falls
  back to the bare `min-age` then. When pnpm's window cannot be written (a `freeze` or `latest`
  default), `sync` no longer leaves `minimumReleaseAgeExclude` untouched: it drops the entries
  without versions it would not write, keeps every version-qualified entry, and writes an explicit
  `[]` when a selector was withheld or left out and nothing remains. `sync` also never removes an
  existing `minimumReleaseAgeExclude` any more: a list it empties, including one under a policy
  that no longer names any selector, stays as `[]`, so exclusions pnpm inherits from user or
  global configuration (such as `["*"]`) stay masked.

- **A resolve that moves a manifest-only exact pin is refused.** pnpm records one specifier per
  importer, so an exact pin in a second install field (`devDependencies: 20.14.5` beside
  `dependencies: ^20.11.1`), or in a member the run excludes, was invisible to the lock checks: a
  sibling candidate's resolve could move the package past it and the move was reported as
  collateral. The exact pins of every manifest the lock names (`v`-prefixed spellings included)
  are now read before the apply, whatever the plan touches and whether or not the manifest is a
  link, and a settled lock that newly violates one at its owning member is refused with the
  manifest, field, pin, and resulting version named; the recovery holds the culprit as a resolver
  conflict and lands the rest. npm judges each candidate against the state the earlier landings
  left, so only the candidate that moved the pin is rolled back. `--rewrite` and
  `fix --downgrade-pinned` exempt only the active change's own rewritten pins, judged against the
  version cooldown wrote. The guarantee covers pnpm and npm lockfile v2/v3, the formats that record
  a resolution per member; yarn, bun, and npm v1 locks attribute none, so their exact pins are not
  yet protected this way.

- **npm-family dependencies are judged by every install field that declares them.** A package in
  both `dependencies` and `devDependencies` (or `optionalDependencies`) of one manifest is capped by
  the strictest explicit bound across them, and moves lock-only only when every one admits the
  target. An exact pin beside a range, in another field or another workspace member, is no longer
  rewritten by the Auto widen: the move is reported with a new `pin_held` skip reason naming the
  pin, and `--rewrite` (or `fix --downgrade-pinned` for a downgrade) rewrites it, except that on
  pnpm a pin beside another workspace member's range stays held until it is edited. A held downgrade
  fails `fix --strict`; a held major still tries its in-line release. `explain` lists one
  declaration per distinct range. The skip-reason set is part of the JSON contract, so
  `schemaVersion` is now `7`.

- **pnpm `sync` writes only the selectors pnpm matches the same way.** pnpm's
  `minimumReleaseAgeExclude` knows only `*` and a leading `!`, so a `latest`/`allow` selector using
  other glob syntax (`@types/{node,react}`, `react-?om`, `[a-c]*`, `**/foo`) exempted different
  packages on pnpm's side. Such a selector is now left out of the native list and reported as a
  `stricter_native` warning, so pnpm's own age gate keeps applying to the packages it matches; an
  admitted exact version is dropped only when a written selector covers it under pnpm's matcher.
  When every selector is left out and nothing else remains, `sync` writes an explicit
  `minimumReleaseAgeExclude: []` instead of removing the key, so inherited exclusions stay masked.

## v0.0.27

- **Cargo upgrades no longer raise an in-range requirement by default.** Without `--rewrite`, a
  widen leaves a requirement that already admits the target as written: `shared`'s `pest = "2"`
  stays `"2"` for pest 2.9.3, so a nested workspace that resolves the same path crate keeps a
  valid lock. A precise pin that another locked crate blocks (pest 2.9.3 pins
  `psm = "=0.1.24"` while `stacker` holds psm 0.1.32) is retried with that crate released, for a
  bounded number of newly named blockers, and lands only when every planned target stays put; the
  released crate's move is reported as a collateral row. A crate the project declares directly is
  never released outside the plan, so the pin is held instead.

- **Cargo diagnostics stay plain under `CARGO_TERM_COLOR=always`.** cooldown runs cargo with color
  turned off, so the conflicts it parses and the details it reports carry no escape codes when the
  environment requests color, as CI runners commonly do.

- **A lock another project's manifest edit leaves unresolvable is repaired in the same run.** A
  lock current at the start of the run that later fails to resolve after one of the manifests it
  reads changed is re-resolved by releasing only the locked crates Cargo's conflict names, then
  gated by a `fix` pass like a lock the run staled. Previously the project failed with "cannot
  faithfully isolate this Cargo project".

## v0.0.26

- **uv honors package-level `min-age` rules.** A `[tool.uv.package."<name>"]` rule, or an
  unqualified `[package."<name>"]` one, now reaches uv's own per-package cutoff. `sync` writes it
  into the repository `uv.toml` as `exclude-newer-package` beside `exclude-newer` (a `0d`,
  `latest`, or `allow` package as `false`) and removes the entry again when the rule goes away.
  Every uv command cooldown runs passes the same `--exclude-newer-package` overrides, so `check`,
  `fix`, and `upgrade` no longer fail to resolve an exempted release that uv previously filtered
  out under the default window.

## v0.0.25

- **Previews and dry runs stage declared npm patch files.** `outdated`, `explain`, and
  `upgrade --dry-run` resolve in a throwaway copy, which now includes every patch named by
  `patchedDependencies` in `pnpm-workspace.yaml` or `package.json` (pnpm and bun). pnpm hashes
  those files while resolving, so a project with patched dependencies previously failed every
  trial with `ENOENT` and reported each candidate as blocked.

## v0.0.24

- **Cargo retries reuse rejections for identical resolution inputs within a run.** Tentative
  widens, individual precise pins, and failed seeds skip Cargo when the complete manifest, lock,
  follower, and Cargo configuration bytes match a restored resolver rejection. Keys include the
  original project root, ancestor and Cargo-home configs, referenced local inputs, resolution
  environment, and metadata mode. Uncaptured source directories, optional input read failures,
  and non-resolver failures bypass reuse. Reused pins retain Cargo's explanation; interruption
  and topology checks still run. Debug logs count memo hits and misses for pin batches and whole
  graph resolves. The global `--no-memo` flag
  (or `COOLDOWN_NO_MEMO=true`) disables rejection reuse while retaining HTTP caching;
  `--fresh` / `--no-cache` disables both.

- **Cargo major upgrades widen candidates together before retrying individual pins.** Each widen
  round seeds all remaining targets in one resolved transaction, including targets refused under
  the previous manifest constraints. Partial landings are restored and replayed with only their
  retained manifest edits; earlier member targets stay protected through subsequent individual
  widens and no-op pin batches. Failed probes and individual widens restore exact manifest and
  lock bytes, permissions, and captured absence, while individual retries still provide Cargo's
  rejection explanations. Debug logs report round and process counts plus input fingerprints for
  individual attempts; fingerprint hashing runs only when debug logging is enabled.

- **An interrupted run rolls back instead of leaving its trial state behind.** A signal killed
  cooldown wherever it was, so `Ctrl-C` during a pnpm `upgrade` left the temporary resolver
  overrides in `pnpm-workspace.yaml` (re-quoted, with the block's comments gone), and any in-place
  trial left its half-applied manifests and lock. The first `SIGINT`, `SIGTERM`, or `SIGHUP` now
  stops the package manager cooldown is running together with its descendants (killing them after
  10 seconds if they ignore the request), refuses to start another or to accept, publish, or sync a
  result, and lets the run unwind through its normal rollback before exiting `130`. A second signal
  quits immediately.

- **pnpm no longer hangs on an invisible prompt.** Run from a terminal, cooldown handed pnpm the
  terminal as its input while capturing its output, so when pnpm 11 asked whether to add an
  immature version to `minimumReleaseAgeExclude`, the question never appeared and the run waited
  forever. Package managers now run with no input, so pnpm fails the step instead of asking, which
  cooldown already handles.

- **pnpm keeps exact exemptions for releases admitted by cooldown.** An upgrade through a
  shortened security or package window could leave a young version in `pnpm-lock.yaml` that
  pnpm's native `minimumReleaseAge` rejected, failing final verification and a developer's next
  install. Successful settlement now persists version-qualified `minimumReleaseAgeExclude`
  entries with the lock, and rejected trials restore both files. `sync` evaluates the current
  lock with the check policy, including advisories and baseline acknowledgements, to retain
  needed entries, add missing ones, and remove obsolete ones. Tolerated transitive violations
  receive no exemptions. Evaluation failures warn and preserve existing exact entries while
  still syncing the window and policy globs.

- **Cargo pin batches use one seeded resolve first.** Planned targets are seeded into `Cargo.lock`
  together and reconciled once. Exact landings and collateral dependency updates are kept; a
  seeded target landing at an unrequested version or a resolver failure restores the validated
  pre-seed state and splits the batch deterministically. Only failed leaves, lone changes, and
  targets left at their original version need individual precise pins, preserving Cargo's
  per-candidate rejection explanations, and a target refused on its own stays out of later seeds
  for the rest of the run instead of failing and bisecting every batch that carries it. Generated
  workspace-hack edits follow verified landings only. Local failures and interruptions propagate without bisection, and paths rejected by the
  mutation journal are never used for seed restoration. Progress counts native resolver invocations;
  debug logs report resolve, seeded, landed, bisected, and per-crate counts.

- **Cargo upgrades settle on a cooled, coherent graph.** Before holding an upgrade for fresh
  transitives, `upgrade` tries the existing `fix` cascade and re-plans until fresh versions are
  pinned to mature releases or the graph stops changing. If the target still cannot land, it tries
  up to three joint lower-target trials for the rejected candidates, then up to three individual
  trials per rejected candidate when joint trials cannot settle the group. Every fallback retains
  the accepted upgrades and reports the version that lands. A batch that introduces an incompatible
  line of an authored member's direct dependency is held with the crate and versions named; generated
  workspace-hack declarations do not drive that guard, and different package sources are judged
  separately. `--fail-on-new-duplicate` also gates Cargo's growth in distinct resolved versions.
  The residual cooldown gate compares exact package/version identities, so replacing one fresh
  version with another no longer passes just because the number of violating copies stayed
  constant.

## v0.0.23

- **`include-hidden` scans named dot-directories.** Detection skips every directory whose name
  starts with `.`, so a repository keeping real projects under `.github/scripts` or an agent-tooling
  directory had them silently left out of every run, including the `check` gate.
  `include-hidden = [".agents", ".github"]` under `[global]` or a `[<command>]` table (or
  `--include-hidden <glob>`, which replaces the config list for one run) walks those directories
  like any other. Patterns use the `exclude-folders` `.gitignore` semantics and merge the same way,
  and each one is matched against the dot-directory itself, so a virtualenv or cache nested inside
  (`.github/scripts/.venv`) stays skipped unless it is named too. `.git` is never scanned,
  `exclude-folders` still prunes an included directory or anything below it, and gitignore handling
  is unchanged. Without the key, detection is exactly as before.

## v0.0.22

- **A requirement rewrite keeps the trailing comment on its line.** `upgrade` replaced the whole
  value of a bumped entry, which dropped a same-line comment such as
  `html5ever = "0.39"  # must match markup5ever_rcdom` — often the only record of why the
  requirement is what it is. The Cargo manifest rewrite and the `sync` value writer now carry the
  old value's spacing and trailing comment over to the new one.

- **A lock the run staled itself no longer fails `upgrade` or `fix`.** In a monorepo whose
  cargo-fuzz crates and nested workspace reach root workspace members through `path` dependencies,
  `upgrade --major` rewrote the root's `[workspace.dependencies]` (`html5ever = "0.39"` to
  `"0.40.1"`), which staled the other projects' locks mid-run; each then failed with
  `Cargo.lock is stale in …/incubator` and the run exited `4`, although every lock had been current
  when it started. A source-mutating run over several projects of one tool now records which locks
  are current before anything moves (for the tools `--lock` can refresh: cargo and pnpm). A
  recorded lock found stale at its project's turn is refreshed with the `--lock` command, reported
  as a `stale_lock` warning naming the cause, and gated by a `fix` pass under the run's
  `--transitive` mode before the requested pass, since the upgrade would otherwise accept whatever
  too-fresh release the refresh resolved as its baseline. A lock a later project stales after its
  own turn is caught by a probe once every project has run, and its project runs again the same
  way, at most once per recorded project before a lock still stale is reported as an error. A lock
  that was stale before the run began keeps the ordinary `stale_lock` handling, and `--dry-run` is
  unaffected.

- **A Cargo project with no `Cargo.lock` no longer escapes the gate.** Detection keyed on
  `Cargo.lock`, so a `Cargo.toml` without one was either not a project at all (`no supported tool
  detected`, exit 3) or — nested under a detected root — silently assumed to belong to it, and
  `check` reported green over dependencies that were never evaluated. The confirmed case is a
  workspace whose `fuzz/` crate declares its own `[workspace]` and gitignores its lock, as
  cargo-fuzz does: a crate with no lock resolves to the newest release of everything at build time,
  which is precisely what cooldown exists to prevent. The marker is now `Cargo.toml`, and which
  `Cargo.toml` is a project of its own is decided by cargo's own ownership rules
  (`Workspace::find_root`, plus the `path`-dependency closure) rather than by where a lock happens
  to sit. A nested manifest is a project of its own unless the resolve of a project the run
  evaluates already covers it, computed from those projects outward: a workspace resolves its
  members — the directories its `members` globs match, the root package when the root manifest
  declares `[package]`, and the in-workspace `path` dependencies those pull in, which cargo makes
  members too, whether they lie inside the workspace directory or outside it with their own
  `package.workspace` pointing back at this root, minus whatever `exclude` names unless `members`
  names it as well — and then every `path` dependency those members reach, through
  `[dependencies]`, `[build-dependencies]`, and the `[target.<cfg>.…]` forms. A `members` entry
  spelled `./a` or `a/` means the directory `a`, and a member's `dep = { workspace = true }`
  resolves through the root's `[workspace.dependencies]`. Two kinds of edge stop at the members.
  `[dev-dependencies]` count for members only, since cargo locks its members with dev units enabled
  but activates everything beyond them as an ordinary dependency with dev-dependencies off, so a
  crate reachable only as a reached package's dev path dependency is in nobody's lock and is a
  project of its own. An `optional` path dependency of a reached package is not followed either —
  that one is cooldown's own rule, not cargo's: the edge is skipped whether or not a feature
  enables it, because only the resolve knows which features are on, so such a crate is gated on its
  own lock (reporting a missing one rather than passing silently) or dropped with
  `exclude-folders`. (The mirror is a known limit: a non-member's own `[dev-dependencies]` are in
  nobody's lock either, and cooldown gates the crate through the project that resolves it rather
  than gating what only its standalone test build would fetch.)
  A plain `[package]` is the single member of its own implicit workspace and resolves the same
  closure. Only projects the run actually evaluates can cover anything: a workspace that was
  pruned, ignored, or never scanned covers nothing. A manifest
  declaring `[workspace]` is always a project, since cargo forbids a workspace root from being
  another workspace's member; a manifest an enclosing root neither lists nor `exclude`s stays with
  that workspace instead, because cargo refuses to build such a crate standalone and nothing else
  resolves it, which is exactly where fixture crates commonly sit; and a `package.workspace`
  pointer at a root that does not list it is a project of its own rather than a silent member.
  Below a detected project a vendored crate (`cargo vendor` output, marked by
  `.cargo-checksum.json`) and `cargo package`'s unpacked output under `target/package` are never
  projects: cargo loads neither as a package of the surrounding build. `-C`/`--dir` follows the
  same rule: pointing the run at a directory another project resolves now runs that project,
  wherever its root sits, instead of the project that merely encloses the directory — which could
  read a lock saying nothing about it.

  Two green-to-red transitions follow, both deliberate. A repository whose only Cargo project
  gitignores its lock now fails with exit 4 and a `stale_lock` error where it previously said `no
  supported tool detected` (exit 3), and one that also holds a non-Cargo project now fails where it
  previously passed. And a crate the enclosing workspace `exclude`s is a project now whether or not
  it has a lock — the ownership rule decides detection, not the lock — so an excluded fixture,
  example, or fuzz crate that *does* have one is gated for the first time and can surface
  violations in a repository that was green yesterday. The `stale_lock` error names the project and
  the remedy: run `cargo generate-lockfile` there and commit the lock, then `cooldown fix` to mature
  the fresh resolve, since a lock generated from scratch resolves everything to its newest release
  — or drop the directory with `exclude-folders` if the crate is never built. `check --lock` and
  `outdated --lock` generate the missing lock in place. `--allow-stale-lock` downgrades the failure
  to a warning saying the project went unevaluated, and now does so on `upgrade` and `fix` too:
  before, those still failed on a lock met before any mutation, contradicting the flag's own
  documented promise. `baseline` still fails on it, since skipping a project there would let
  `--prune` drop that project's acknowledgements.

  For adapter authors: `ToolRead::nested_lockfile_root_escapes` became
  `ToolRead::nested_ownership(primary: &[Utf8PathBuf], nested: &[Utf8PathBuf]) ->
  Vec<NestedOwnership>` — handed both sides of the scan so it can only answer from projects that
  exist, batched so an adapter can memoize its manifest loads across a whole workspace's members,
  and answering `Enclosing` / `Standalone` / `Root(path)`, where the named path must be one of
  `primary` or a directory the same batch answered `Standalone`. `ProjectDetection` collapsed into `ProjectMarker`
  (`ToolRead::project_marker`, field `marker` rather than `lockfile`), and
  `validate_manifests_without_lock` is gone — a `resolver.lockfile-path` project is still rejected,
  now per project at run time rather than at detect time. Left for later: bundler, hex, and swift
  have the same shape (an unambiguous manifest without its lock is silently not a project); the
  npm-family and pyproject-based tools cannot, since a lockless `package.json` or `pyproject.toml`
  does not say which tool owns it.

## v0.0.21

- **A cargo-hakari workspace-hack follows upgrades instead of being one.** A workspace-hack's
  `[dependencies]` are generated from the lock — one entry per crate and compatibility line,
  hash-aliased when several majors coexist — and cooldown read every entry as an ordinary direct
  dependency: each `0.x` line was a `--major` candidate, each candidate was attributed to the hack,
  and the resolve then reported each one `blocked`, since the version is decided by whichever real
  crate pulls it in. On a 445-member workspace that was 24 of 30 blocked rows. A member declared
  in the new `[tool.cargo] generated-members = ["workspace-hack"]` is a follower: nothing it
  declares is direct (a crate only it declares is a transitive of the members that reach it, still
  gated by `check`), nothing it declares holds a row, and when `upgrade`/`fix` moves a crate an
  authored member declares, the hack's entry for that version — hash-aliased or not — follows in
  the same step (bumped, or dropped when the sibling entry for the target major already projects
  that line, as a regeneration would merge them), so `cargo metadata --locked` still passes and
  no crate gains a second copy for the projection's sake — including a companion the move drags
  to another line (`toml_edit` behind `toml`), whose projection follows after the pin phase. A
  run that rewrote a projection ends
  — and the hack's own edges moving is that follow, so they are no longer reported as `rebound`
  edge rows (the real sweep's 11 rebound rows were all the hack's). Such a run
  with a `stale_lock` warning telling you to regenerate it (`cargo hakari generate`); a dry run
  or `outdated`'s policy preview says it would. Detection is never inferred:
  the declaration is the only way in, by exact member name, and a name that matches no member is
  a config error in every command, so a stale entry cannot quietly stop covering a manifest. An
  undeclared member whose manifest carries the `### BEGIN HAKARI SECTION` marker earns a hint (an
  explicit `generated-members = []` silences it), a declared member whose projection declares
  crates nothing authored reaches any more is reported stale, and `cooldown config` prints the
  resolved list with the file that declared it (`--json`: `generatedMembers`). Adapters gain
  `ToolRead::manifest_notices` and a `generated_members` capability; the JSON `configItem`
  gains an optional `generatedMembers` object.

## v0.0.20

- **Held rows say why.** A candidate the whole-graph resolve kept below its target and one the
  resolve rejected outright shared one sentence, `the resolver rejected this change`, and the
  rejected one's explanation was cut at the resolver's first line, so a `--json` `blockedReason`
  ended at `No solution found when resolving dependencies:`. The two outcomes are now distinct
  skip reasons: `graph_ceiling_held` (the resolve succeeded; another package's requirement caps
  the candidate, and the way forward is that package maturing or moving) and `resolver_conflict`
  (the resolve failed with the candidate in it). A rejection carries the resolver's whole
  explanation from its failure sentence on, folded onto one line, so uv's `Because
  litellm==1.91.5 depends on openai>=2.20.0,<3.0.0 … your project's requirements are
  unsatisfiable` reaches the row and `blockedReason`. A uv ceiling names the capping package
  with the requirement and marker it declares, read from the lock for a workspace source and
  from the release's PyPI metadata for a registry package, since a modern `uv.lock` records only
  the resolved edge for those; a cap two packages share no longer falls back to an unattributed
  message, and a cap the candidate's own release creates names the sibling it cannot have. When
  one of the capping package's next releases lifts the cap, the row says which release and where
  it stands against the window. The ceiling reason applies to every whole-graph adapter (cargo,
  go, pnpm, deno, and the app-side landing check), so a JSON consumer that keyed the held set on
  `resolver_conflict` alone must accept `graph_ceiling_held` too.

## v0.0.19

- **Ecosystems run in parallel.** `outdated`, `check`, `upgrade`, `fix`, and `baseline` drove
  every project one after another, so a polyglot repository waited on crates.io, then PyPI, then
  the npm registry in turn. Each detected tool now runs in its own lane and the lanes run
  concurrently, whether the tools live in different directories or share one; a lane's own
  projects still run in order, since concurrent invocations of one package manager block on its
  own cache lock. Only tools that rewrite the same manifest take turns under `upgrade`, `fix`,
  or `--lock`: uv and poetry both own `pyproject.toml` and every npm-family tool owns
  `package.json`, so two of them at one root, or one nested in the other's workspace, run in
  turn (`--dry-run` mutates a throwaway copy and reads side by side too). To make that true the
  lease that serializes cooldown runs on a project is now held per manifest family rather than
  per directory, so a cargo run and a uv run at one root never wait on each other, in one
  process or two, while uv and poetry still do. Each adapter declares the file its lease
  guards, so pixi, which is detected by `pixi.lock`, takes turns with uv and poetry when its
  tables live in `pyproject.toml`. The lease file is now named for the directory and the
  family, so a cooldown older than this release does not see this release's leases, nor the
  reverse: do not run the two side by side in one repository. `--build` steps run one at a
  time across ecosystems, in this process and against other cooldown processes at the same
  directory, since every ecosystem installs into the environment shared there (`node_modules`,
  `.venv`); so do the upgrades of tools whose native command installs as it pins (`poetry add`,
  `conda install`, `bundle update`, `mix deps.update`, `swift package update`). `--jobs <N>` (config `jobs`, `COOLDOWN_JOBS`)
  caps how many tools run at once; `--jobs 1` runs them one after another. Reports, their
  order, and the exit code are unchanged (`baseline` now evaluates every project before
  reporting a failing one). The interactive progress display shows one block per live tool,
  and the plain transcript names the tool and project on every per-project line.

- **`explain <pkg>` explains the decision, not only the window.** `explain` printed the
  min-age layer table and nothing else, so four packages blocked for four different reasons
  produced byte-identical output, and the only way to learn why one was blocked was a full
  `upgrade --dry-run` over the whole graph — four minutes on a 2100-package workspace — to read
  one row. `explain` now leads with the decision: one `verdict:` line per resolved version (the
  `outdated` row — status, current and adoptable versions, blocker, cooldown position) and, for a
  blocked one, `reason:` with the sentence `upgrade` prints, computed by the same evaluation and
  upgrade-policy verification `outdated` runs (the resolver against a throwaway copy), scoped to
  the one package so it takes seconds rather than minutes — judged on its own, so a hold that only
  arises between two candidates of one batch shows in `outdated` but not here, and skipped under
  `--offline` with a note saying so (`outdated` now says so too); then `declared by:`, every
  member's declared range, resolved version, and manifest fields (`[peerDependencies]` shows a
  peer-only declaration), with the excluded members marked, manifest-only declarations included;
  then the window trace as before. `--json` carries `verdicts` and `declarations` beside
  `excludedMembers`, which 0.0.18 already emitted as a top-level key — the verification's
  "appears for none of them" was run with the 0.0.17 binary on `PATH`.

- **Every blocked `outdated` row carries its reason.** In one table five rows were `blocked` and
  only `typescript` said why (`blocked by eslint-config-next`); `pdfjs-dist`, `solid-js`,
  `tailwind-merge`, and `zustand` were blocked for four different reasons `upgrade` states
  precisely, and the bare status read as "no known reason". Each blocked row now carries the
  reason the upgrade resolve gave — the same sentence its skip row prints — as `blockedReason`
  in `--json`, and `outdated --why` prints it below the table. The status column keeps naming the
  blocker when one was named; the reasons are sentences too wide for it, so the flag is the
  answer on the terminal.

- **A new duplicate copy can be refused, and its requirer is named.** After `solid-js` was
  correctly rolled back, upgrading `vite-plugin-solid` pulled a *second* `solid-js` into the graph
  and the run committed the lock with only a warning: `@solidjs/start`, used by four production
  apps, bound 1.9.15 while the apps bound 1.9.14 — two Solid runtimes with separate owner/observer
  registries, breaking reactivity with `tsc` and the test suite green. The detection was right and
  the severity wrong for such packages. `[tool.pnpm] single-copy = ["solid-js", "react"]` now
  names the packages that must stay single-copy: a settlement that adds a second copy of one is
  refused, the lock restored, and the candidate whose landing added it held with the copy named,
  exactly as a partial landing is — even when the second copy is the one an exclusion asked for,
  and when the name was absent before the run and arrives at two copies at once, held by
  dependents or by importers. A listed name already at several copies before the run has that
  standing split reported rather than refused, since no candidate introduced it; a copy a run adds
  beside it is refused like any other, and a copy that merely moves to another version is not,
  since the count of distinct copies is what the gate judges. `--fail-on-new-duplicate` (config `fail-on-new-duplicate`) gates every package for
  a run without naming any, and says so when the run's tool has no settlement guard to honor it.
  The list merges across config files like `exclude-folders` (a plain array adds, `[]` clears,
  `{ replace = […] }` replaces), so a nested workspace listing one runtime of its own cannot
  un-gate the root's; entries are exact package names, and a glob such as `@scope/*` is a config
  error rather than a gate that silently matches nothing. The warning for an ungated copy now names the requirer from the settled lock's own
  edges (`required at 1.9.15 by vite-plugin-solid@2.11.14`) instead of `pulled in by another
  package's requirement`, which had forced a hand-grep of the `snapshots:` section. Names in
  `pnpm-workspace.yaml`'s `overrides` are deliberately not gated by default: an exact override
  already keeps its copy single, and a ranged one is as often about forcing a patched transitive
  as about running a package once — the default is unchanged, list the names you mean.

- **A partial pnpm landing names its structural cause.** Three rollbacks in one workspace shared
  one cause the row did not name: an importer declared the package only in `peerDependencies`,
  which pnpm auto-installs and records in that importer's lock entry, but `pnpm update` has no
  install field to advance, so its copy stayed at 5.0.14 while every sibling took 5.0.15 — and
  `--rewrite` was inert, correctly, since the declared range already admitted the target. The
  row now checks the importers left behind and says `` @acme/viewer declares zustand
  only in `peerDependencies`, which `pnpm update` cannot advance; declare it in `devDependencies`
  as well to let it move `` (an application, `private: true`, is told to move the entry to
  `dependencies` instead). The rollback itself is unchanged.

- **A second copy the resolve adds is a `duplicate_copy` warning, not a `held` one.** An
  `outdated` run summarized `8 held` while its warning block held thirty `warning [held]` lines,
  and a reader reconciling the two could not: the summary counts rows whose status is `held`
  (pins, bounds, ceilings), while every one of those warnings was a new duplicate copy the
  preview's resolve had committed (the `@rollup/rollup-*` platform packages at two versions after
  `rollup` was rolled back) — nothing held, a copy added. Those warnings, and the one for an
  excluded importer left on the old copy, now carry their own `duplicate_copy` kind, and the
  warning for an excluded importer whose copy pnpm re-resolved within its own range carries
  `excluded_moved` — a move, not a hold. The diagnostic-kind set is part of the JSON contract, so
  `schemaVersion` is now `6`.

- **`check`'s stale-lock error names the project.** `upgrade` reported `Cargo.lock is stale in
  /repo/incubator; run …` while `check` said only `Cargo.lock is stale; run …` for the same
  condition — in a repository with five Cargo locks (a parked nested workspace, standalone fuzz
  and wasm projects) the one to refresh had to be inferred from the dependency count dropping
  between runs. The lock-currency probe's detail now names the project root for cargo, go, uv,
  and the npm family (`pnpm-lock.yaml is stale in /repo/apps: <pnpm's own reason>`), in the
  error, in the `--allow-stale-lock` warning, and in `outdated`. A detail probed in a throwaway
  copy (`--dry-run`, the `outdated` preview) names the source project, not the temp directory the
  copy lived in.

## v0.0.18

- **A pnpm pin that lands in only some importers is rolled back, never committed half-applied.**
  The joint `pnpm update` could land a candidate in most importers and leave a peer-bound one on
  the old version, then report the candidate as a resolver rejection while committing a lock that
  held both copies — a duplicate `solid-js` no row accounted for, invisible to `lock re-verified`
  and to `check`. The apply now judges every exact pin per importer: a partial landing rejects
  the candidate, restores the lock, and
  re-resolves the rest of the batch, with the skip row naming the importers that took the target
  and those that did not. A package the resolver splits on its own — floated in only some
  importers without being pinned — is refused with the split named, so candidate isolation holds
  the responsible candidate instead of certifying a lock with a new duplicate copy; a
  split whose managed importers agree on one version, with only excluded importers left behind on
  the old one, is committed and reported as a warning naming them. A candidate now counts as
  landed only when *every* declaring importer reached the target.
- **pnpm workspace splits are judged against the target.** Two importers declaring a package under
  different ranges (`^2.11.12` and `^2.11.13`), or resolving one range at two versions, were held
  as "declared with incompatible ranges" even when every range admitted the matured target — seven
  in-range updates in one sweep, two of them with open Dependabot PRs. A name now splits only when
  some declared range provably excludes the target or cannot be judged (a `||` union, a hyphen
  range, a dist tag, a bare exact version): `^4.17.20` beside `^4.17.21` takes `4.17.22`, while
  `~7.3.0` beside `^7.0.0` still holds `7.4.0` and `^3.4.19` beside `^4.3.3` still holds the v4
  line. The hold's row now names the ranges that exclude the target and the action that converges
  them. A line declared through a `catalog:` specifier is held with the catalog row while a sibling
  line on a plain range that admits the target still lands, and a git or tarball resolution in one
  importer no longer counts as a version line beside a registry one. A second copy the resolve adds below
  the importers' view — a transitive requirement pulling an older line — is now named by a warning
  instead of passing silently.
- **`exclude-folders`/`exclude-packages` reach the pnpm split evidence.** An excluded importer's
  declaration still counted toward the workspace split (two excluded importers on `mongoose@9.8.0`
  vetoed the one managed importer's `9.9.3`), and could still be reached by a pin. Excluded
  members now travel with every mutation plan: they contribute neither a range nor a resolved
  version to the split judgment, are never named in the update, their manifests are never
  rewritten (the workspace root's included, which the widen path used to treat as an owner of
  every declaration), and their exact pins and declared bounds no longer hold or loosen a managed
  row. `pnpm update` itself re-resolves the named package in every importer whose range admits a
  newer version whatever the filter (verified against pnpm 10: the filtered importers get the exact
  target, every other one the newest version its own range admits under the release-age floor), so
  an excluded importer's copy can move too; that move is committed and reported as a warning naming
  the importer and the package rather than blocking the upgrade, which would reinstate the veto. A
  settlement that changes an excluded importer's entry beyond that (a changed specifier, an entry
  appearing or disappearing, a version its range provably excludes) is refused and the responsible
  candidate held with the drift named.
  `explain <pkg>` lists the
  excluded members declaring the package (`excludedMembers` in `--json`) instead of dropping them
  silently. With the target-aware split rule above, removing the exclusion no longer restores the
  hold either: an importer on the same range resolved at another version converges with the rest.
- **`--rewrite` converges a genuine pnpm split.** The split hold ran before the rewrite mode was
  consulted, so `--rewrite --major` on a `^2.6.0`/`^3.6.0` split was byte-for-byte identical to
  the run without it and the row named no way forward. Under `--rewrite` a split name is now
  pinned to its target and every declaring importer's range widened to admit it; without it the
  hold stands and its row names `--rewrite`. A name planned at two targets (a `^22` and a `^25`
  line each advancing within itself without `--major`) cannot be pinned by one joint update — even
  when one permissive range admits both targets — and stays held with a row saying what would
  converge it rather than blaming the ranges.
- **The advisory feed covers pnpm workspaces.** Every pnpm package was withheld from the feed
  because `pnpm-lock.yaml` records no per-entry `resolved` URL. A lock entry served from the
  configured registry by name carries only `resolution: {integrity: …}` (a `tarball`, `repo`/
  `commit`, or `directory` field marks anything else), and `pnpm config list` states the effective
  registry, so pnpm identities are now granted from that pair: the entry must be registry-shaped,
  no readable `.npmrc` or `pnpm-workspace.yaml` routing key may reroute it (the workspace file
  ranks above the project `.npmrc`, as pnpm ranks them), and at feed time pnpm's
  effective `registry` must be stated and public — an unstated registry or a failing query
  withholds every package, an `@scope:registry` override only its scope, all through the existing
  `advisory_ecosystem_unsupported` warning.

## v0.0.17

- **Cargo's lock-currency probe no longer fails on a checkout whose crates are not cached.** The
  probe behind `check`/`outdated` ran `cargo metadata --locked --offline`, but `cargo metadata`
  reads every package's manifest, so on a fresh checkout (a CI runner that had not built yet) it
  failed to download the crates and reported a tool failure, and in offline mode cargo narrows
  the resolver to cached versions, which turned a genuinely stale lock into a resolver conflict
  instead of the stale-lock diagnostic. The probe now runs the same `cargo metadata --locked` the
  graph read uses, so a stale lock is reported as stale and a current one is read after cargo
  fetches what it needs.
- **Running from an excluded directory scans it instead of reporting nothing.**
  `cooldown -C incubator check` (or `cd incubator && cooldown check`) under a repo-root config that
  lists `incubator` in `exclude-folders` pruned the directory during detection, scoped the
  enclosing project to zero members, and exited clean having checked no dependency at all. Naming
  a directory now outranks an exclude glob: the selected path and the directories leading to it
  (dot-directories included) are never pruned, the workspace member containing it is exempt from
  `exclude-folders` and `exclude-packages`, members below it (`-C crates`) are in scope unless a
  glob matches them below the selection, and dependencies the tool attributes to no member (a Go
  module's, or the transitive rows of tools that attribute only direct dependencies) stay in scope
  for every command, so a selection never hides a transitive from the gate and `fix`/`upgrade`
  under `-C <member>` may move one only a sibling member needs. A selection the run cannot
  honor is a usage error instead of an empty result: one the run's own `--exclude-folders` names,
  one a `.gitignore`/`.ignore` rule hides (the error names `--no-gitignore`), or a `-C` path that
  is not a directory. A selection nothing covers evaluates zero dependencies and says so with a
  config warning.
- **Exclude lists can be cleared or replaced by a nearer config.** A plain
  `exclude-folders`/`exclude-packages` array still adds to the list it inherits from a
  lower-precedence file or from `[global]`; an explicit `[]` now clears that list (it was a silent
  no-op), and `{ replace = [...] }` swaps it for the given patterns (`{ extend = [...] }` is the
  explicit spelling of the plain array; an empty `extend` is rejected as a likely mistake). Each
  key merges on its own — a `[tool.cargo]` replacement affects only the inherited `[tool.cargo]`
  list, and a `[outdated]` replacement shadows `[global]` for `outdated` alone — and the sections
  resolve within each file before the files fold, so a repo-root `[outdated]` replacement drops
  everything the global config contributed for `outdated`. Two alias tables of one tool that both
  set the same exclude list, and an exclude list in a nested `cooldown.toml` (which sets policy
  only), are config errors now instead of one table silently winning or the list being silently
  ignored.
- **`check --lock` and `outdated --lock` refresh `Cargo.lock`.** The cargo adapter had no
  standalone lock refresh, so the flag was a silent no-op for Rust projects and a stale lock still
  failed closed. It now runs `cargo update --workspace`, the minimal refresh: a missing lock is
  generated and the workspace members' own requirements re-resolved, while a locked version the
  manifests still admit stays where it is — the refresh never floats the existing graph; what a
  manifest change invalidates is re-resolved or dropped, and what it adds is gated like everything
  else. Only the projects the run evaluates are
  refreshed (`-C incubator` leaves the enclosing workspace's lock alone). A refresh cargo rejects
  is an error even under `--allow-stale-lock`, `--lock --offline` is rejected up front as a usage
  error, the flag remains a no-op under `--dry-run`, and a tool without a standalone refresh now
  says so with a warning instead of silently reading the existing lock.

## v0.0.16

- **`fix` plans co-moving families instead of reporting them graph-held.** A family of too-fresh
  versions whose members' requirements floor each other (icu's libraries beside their exact-pinned
  data crates) held itself in place: every member was reported "the resolved graph requires that
  version" while the floors came from siblings `fix` wanted to move — a hold conditioned on the
  very resolution being questioned. The cargo adapter now attributes each graph floor and exact-pin
  ceiling to its requirer node, and fix planning discounts constraint edges whose requirer is
  itself a violation in the same round: the whole family enters one plan. When the per-package pin
  passes cannot land such a group (icu's tilde requirements admit no member-by-member order), the
  adapter seeds every rejected planned node at its target in the staged lock and reconciles the
  family with one resolver invocation — membership changes included: a crate that exists only in
  the fresh era drops out of the lock with it, and a failed reconcile restores the lock and keeps
  the recorded rejections. A genuine hold — a *compliant* requirer demanding the too-fresh version — is still
  left in place, and its warning now names that requirer and its requirement instead of the generic
  graph-held text. Applies to `fix` and to `upgrade`'s transitive reconcile alike.
- **A downgrade no longer strands a dependent's lock edge on an old coexisting release line.**
  When a planned downgrade replaced a node (`uuid 1.25.0` → `1.24.0`) beside a surviving old line
  (`0.8.2`, kept alive by other dependents), cargo's incremental re-resolve could rebind a
  wide-ranged dependent's edge (diesel's `uuid >=0.7, <2`) onto the old line — a build-affecting
  move `cargo metadata --locked` accepts silently. The `preserve` edge policy (the default) now
  restores line continuity: an edge whose binding target vanished is rebound to the unique
  surviving same-line successor whenever the dependent's declared requirement admits it.
- **Lease acquisition waits for a busy project lock instead of failing immediately.** Concurrent
  `cooldown` invocations against one repository (a task runner fanning per-tool gates out in
  parallel) raced on the per-project lock and the losers died with `lock conflict`. All project and
  repository-resource leases now wait for a foreign holder — up to 10 minutes by default,
  configurable via the `COOLDOWN_LOCK_WAIT` environment variable (`"30s"`, `"10m"`; `"0"` or
  `"none"` for the old fail-fast) — printing one `blocking waiting for …` note (naming the
  recorded holder where the blocker is necessarily the exclusive owner). Contention with a
  lock the same process already holds still fails immediately (waiting on oneself never ends), and
  the recovery entry point keeps fail-fast semantics: a live concurrent run means there is nothing
  valid to recover.

## v0.0.15

- **Nested cargo workspaces the enclosing workspace excludes are projects of their own.** Cargo
  project detection kept only the topmost `Cargo.lock` directory, so an excluded nested workspace
  (a monorepo's incubator workspace, a cargo-fuzz project, a nested wasm guest workspace) was
  invisible: its dependencies escaped the cooldown entirely, and a run from inside it scoped the
  enclosing project to zero members and reported an empty, healthy-looking result. The scan now
  carries the dropped nested roots and appeals each one to the new
  `ToolRead::nested_lockfile_root_escapes` hook; the cargo adapter accepts a nested root exactly
  when its manifest declares a top-level `[workspace]` table — a shape cargo forbids from being a
  member, so the enclosing resolve never covered it. Mutation staging learned the matching
  topology: a staged package outside the selected workspace now brings the workspace-root manifest
  its `workspace = true` keys inherit from, instead of dying in the isolated copy with "failed to
  find a workspace root".
- **`upgrade` now advances matured in-range transitives** (the Dependabot-alert class no direct
  pin drags): planning walks the whole resolved graph by default, each transitive advancing within
  its major line, gated by the new `ToolWrite::supports_transitive_advance` capability
  (default `false`). Cargo, Go, and uv advance through their existing pin engines; pnpm advances
  packages no importer declares through temporary major-line-qualified `pnpm-workspace.yaml`
  overrides validated by an override-free settlement install; every other adapter (npm, yarn, bun,
  deno, pip, …) keeps direct-only upgrade planning. A transitive whose dependents exclude its
  matured release, whose name importers declare elsewhere, or whose name resolves to several graph
  copies is reported held with the specific reason. `--transitive hide` restores direct-only
  planning.
- **`--allow-stale-lock` now skips the project's dependency evaluation** instead of evaluating the
  stale graph: a lock the tool cannot prove current yields a counted, warned skip rather than
  verdicts derived from entries the next resolve would rewrite.
- **Go import rewrites are lexical.** A cross-major bump rewrites `.go` import paths with a
  quote-aware scanner instead of plain text replacement: no more doubled `/v2` suffixes, imports in
  strings/comments handled by quote parity, gopkg.in's `pkg.v1` low-major paths rewritten
  correctly, a `+incompatible` module moving onto a `/vN` path rewritten from its base path (and a
  skipped move reported under that base identity), and symlinked trees and nested `go.mod` module
  directories skipped exactly as the `go` tool skips them.
- **pnpm lock repair and truthful holds.** A lock a resolve leaves floated (an importer copy
  outside its declared range) is repaired through the override engine before being declared stale;
  `catalog:`/`workspace:`/`npm:` specifiers are never rewritten by constraint widening, and a
  candidate every declaring importer manages through a `catalog:` entry is held with an explicit
  not-eligible reason instead of surfacing as a resolver conflict; peer-conflict
  blame reads the lockfileVersion 9 `snapshots:` section; a copy that lands beneath a newer
  same-name duplicate is reported as applied (pnpm) instead of vanishing, or rolled back as a
  phantom conflict (npm); and a `pnpm-lock.yaml` that is malformed or written by pnpm 8 or older
  (lockfileVersion < 9) is a clear error instead of an empty, healthy-looking dependency graph —
  including the post-apply diff and transitive-advance verdict reads, which fail the batch rather
  than reporting every candidate unreached.
- **Failures surface instead of hiding**: a candidate dropped during mutation recovery is a
  per-candidate error rather than a silent skip behind `0 errors`, registry fetches retry a lone
  transient transport failure once before failing the row, and resolver-quoted URL credentials are
  redacted even inside comma-glued URL lists — as well as in tool stderr quoted by failure
  diagnostics, semicolon-separated query tokens, and credentials containing unencoded reserved
  characters.
- **`fix` reports net rows.** A package moved across several fix rounds (a collateral float and
  its later downgrade) collapses into one net row, matching `upgrade`'s report contract.
- **`upgrade --strict` tolerates not-eligible holds.** A hold cooldown cannot act on (a
  catalog-managed dependency, a pin with no rewritable requirement) keeps the dependency on its
  already-matured version, so it no longer fails `upgrade --strict`; `fix --strict` still fails
  it, because there the same hold leaves a live policy violation in the graph.
- **`outdated` agrees with `upgrade` for rewritten identities**: a held cross-path Go move
  (`+incompatible` → `/vN`) reported under its base path now reclassifies the outdated item as
  blocked, preserving the documented blocked-equals-held contract.
- **Declared requirements and bounds join by package identity**, so a dependency shipping a
  custom `[lib] name` keeps its edge attribution and its member's deliberate upper bound (a
  widen can no longer rewrite a cap it failed to see), and a plain declaration beside a rename
  of the same package stays on its own node.
- **Preview copies stage local-source topology faithfully**: out-of-tree editable and archive
  sources, in-tree archive files, in-tree directory sources under pruned locations (`vendor/`,
  `testdata/`), and in-tree symlinks are reproduced in the throwaway resolve copy, so
  `--dry-run`/`outdated` previews no longer fail on local-source projects the real resolver
  handles.
- **Breaking library API:** `ToolRead::project_detection` replaces `project_marker` and
  `probe_manifest_without_lock`. Ordinary adapters should wrap their marker in
  `ProjectDetection::Primary`; adapters that must inspect manifest-only roots should use
  `PrimaryWithValidation` and implement the batched `validate_manifests_without_lock` hook.
- **Breaking library API:** adapter parsing and lookup helpers now return named records instead of
  positional tuples. This affects Go path-version splitting; npm lock parsing and install-tree
  resolution; and the public Hex, Maven, pip, and RubyGems resolved-pin parsers. Callers should use
  the documented fields on `PathVersionSplit`, `NameVersion`, `ResolvedInstance`, `ResolvedDep`,
  and `ResolvedPin`.
- **Breaking library API:** `ToolWrite::recover_pending_mutation` now returns a typed
  `MutationRecovery` that distinguishes an accepted publication, a restored preimage, artifact-only
  cleanup, and unchanged state while retaining non-fatal cleanup or durability diagnostics.
  `ToolWrite::ensure_no_pending_mutation` lets the same mutation-side adapter fail a shared read
  session without performing recovery. `ProjectMutationState` pairs a rollback journal with the
  post-apply state observed before any conditional restore.
- **Breaking library API:** `ToolWrite::apply` and `apply_with_observer` now accept a
  `PreparedMutation` instead of independently supplied project, plan, and journal values. Callers
  construct in-place operations through `PreparedMutation::prepare`; isolated adapters require
  `PreparedMutation::prepare_isolated` and reject in-place dispatch. Resilient retries derive
  authorized subsets through `PreparedMutation::subset` while sharing one immutable journal.
  `ToolWrite::mutation_tool` binds the capability to its tool family, and `AdapterSet` registration
  now fails when an adapter's read and write identifiers differ or when that tool family is already
  registered. `AdapterSet::register_read` consequently returns `Result`. `apply_with_observer`
  returns an adapter-boundary postimage. `ApplyAttempt` is now an opaque value constructed through
  `PreparedMutation`; callers inspect its validated `ApplyAttemptOutcome`, preventing a custom
  adapter from pairing another project or write set with a finished result. Adapter-owned pending
  recovery remains outside the application's rollback authority. `ToolWrite::normalize_lock_edges` also
  accepts the prepared capability, and Cargo requires one whose provenance matches the execution
  mode it selected for the platform. `ApplyReport`
  carries non-fatal committed warnings, final edge audits return an `EdgeNormalizationReport`, and
  `CoreError`/`DiagnosticKind` include `PendingRecovery` and `DurabilityUncertain` so a visible
  write whose directory sync failed is not misclassified as lock contention.
  `ProjectMutationFile` also records standard file permissions and rejects non-regular or
  multiply-linked paths so a rollback can restore the file contents and modes without following a
  symlink or mutating an external hard-link alias. Its fields and the
  journal's file list are now private; callers should use `ProjectMutationJournal::capture`, the
  recovery-only `ProjectMutationJournal::from_snapshot`, and the read-only accessors. Journals and
  observed states are bound to the canonical source-project identity, preventing malformed write
  sets and cross-project restoration. `ProjectMutationState::capture` now accepts a validated
  journal instead of an arbitrary file slice. Writable outputs whose ancestors are symbolic links
  are rejected because they cannot be governed by the selected project's mutation lease.
  `capture_state`, `restore_if_unchanged`, and `restore` now use that bound identity instead of
  accepting a project root at each call. Callers can therefore distinguish rollback conflicts from
  visible corrections whose directory durability is uncertain. A multi-file rollback conflict
  emits an indeterminate-state error and never counts previously verified rows as applied.
  `BaselineViolation` now carries a complete `PackageId`, so source-distinct packages cannot share
  transitive-policy authority.
- **Breaking library API:** `ToolWrite::mutation_execution` can provide an
  `IsolatedMutationStrategy` that stages and publishes its own faithful resolver trial. Cargo uses
  this boundary so resolver and edge-normalization trials touch only a disposable project copy;
  the source project receives the accepted manifests and lock through one adapter-owned recovery
  protocol after its complete input and output preimage is revalidated. Strategy preparation and
  mutation recovery now receive the captured `ProjectCoordination` identity. Git-backed
  coordination exposes a `RecoveryAuthority` on Unix tied to the captured common-directory
  identity; project-local non-Git coordination and platforms without verified owner-private
  authority deliberately cannot authorize restoration. Standalone
  `recover_interrupted_mutation` now acquires its own `ProjectWriteLease` instead of accepting a
  freely supplied coordination value, and `recovery_authority_projects` accepts an explicit
  `RecoveryScope` so callers cannot conflate repository-wide and targeted recovery. Recovery scopes
  are now created through the fallible `RecoveryScope::repository` and `RecoveryScope::explicit`
  constructors, which bind lexical spellings to one canonical project identity.
  `recovery_authority_projects` returns both attributed projects and warnings for malformed
  authority that could not be attributed safely. Shared `ProjectReadLease`, `ProjectWriteLease`,
  `RepositoryResourceReadLease`, and `RepositoryResourceWriteLease` types now own the coordinated
  lock protocols used by the application and standalone recovery.
  `ProjectCoordination::resolve_existing` resolves that identity without creating a coordination
  namespace, for validation and discovery paths that must remain side-effect-free.
- **Breaking library API:** `Workspace::explain` now returns `Result<ExplainOutcome>` so pending
  project mutation state and other access-session failures cannot be silently reduced to a missing
  registry.
- Add a cargo `--cargo-edge-policy` for resolved lock **edge bindings** (`preserve` |
  `canonicalize` | `none`; config `[tool.cargo] edge-policy` — cargo-specific, so the key is
  tool-scoped and rejected under any other selector). An incremental re-resolve can silently
  rebind an edge between two coexisting versions a wide declared range admits (diesel's
  `uuid = ">=0.7, <2.0"` beside a `0.8` and a `1.x` line) — a build-affecting change that is
  invisible per-version and passes `cargo metadata --locked`. `preserve` (the default) restores
  such churn to the pre-upgrade binding; `canonicalize` binds each unambiguous crates.io edge to
  the highest satisfying locked version — preferring candidates whose declared `rust-version` is
  workspace-compatible and falling back to the highest satisfying one when none is, using a
  cooldown-owned conservative tier inspired by cargo's `incompatible-rust-versions = "fallback"`
  rule — healing pre-existing bad bindings too, also on a run with no version change to apply;
  `none` only observes. Every corrected, withheld, unaddressable, or surviving rebind that can be
  paired across a stable dependent identity and endpoints coexisting in both snapshots is reported
  as its own
  `restored`/`canonicalized`/`held`/`unaddressable`/`rebound` row, preserving the dependent's full
  source-bearing lock identity. The `upgrade`/`fix` summary counts edge activity apart from
  version changes (`edgesCorrected`/`edgesRebound`/`edgesHeld`/`edgesUnaddressable`); row-level
  `applied` says whether the binding outcome is committed, and a `held` or `unaddressable` row
  fails `--strict`. Cargo resolver and correction trials run in an isolated project copy. Once the
  complete result passes Cargo and cooldown verification, one owner-only, whole-project recovery
  record guards checked publication of the accepted manifests and lock. Its exact digest is
  anchored beneath Git's owner-private common-directory coordination namespace on Unix before
  source publication, so project content alone cannot claim restoration authority. A Cargo source
  mutation that reaches publication without anchored authority — outside a Git worktree — fails
  closed until a trusted external authority is available. On platforms that cannot prove the
  coordination namespace is private to the current user (Unix ownership bits today, so Windows
  always), Cargo instead selects the in-place trial-and-rollback execution every other ecosystem
  uses, keeping its rollback guarantees but without a persistent recovery record. The
  pending-recovery preflight every mutation runs settles as unchanged when a project carries no
  recovery artifacts, so a project that could never have published one is not refused; artifacts
  that are present still require authority. Publication
  includes parent-directory durability on Unix and best-effort directory persistence elsewhere.
  Unknown or unreferenced recovery artifacts are reported and left untouched. The new Cargo-only
  `recover` command discovers public markers, orphaned private artifacts, and trusted authority
  records whose project marker was never published without loading policy, manifests, baselines,
  or registries. Project-visible artifacts use a bounded repository scan; an explicit
  `-C <project>` scans only that subtree and relevant ancestors, including targets inside pruned
  bulk directories without traversing unrelated repository siblings. An unreadable subtree or
  ancestor is skipped with a visible warning naming the path instead of failing the whole
  recovery run.
  Recovery setup failures honor `--json` with the schema-v4 envelope. The command then completes or
  restores a validated interrupted publication without continuing into another mutation. Project
  reads and native-policy sync share target-derived project leases under the Git common directory
  (or a project-local non-Git state directory), while repository-scoped native state has its own
  tool-qualified lease independent of project discovery. User-visible source identities redact
  credentials, non-provenance query values, and non-commit fragments. Config follows the
  per-project repository cascade, and the closed JSON contract is schema v4.

## v0.0.14

- **Interactive progress reports candidate work honestly.** A candidate counted as done whenever a
  resolver operation touched it, so a bisected batch showed work finished before it settled and the
  display could complete while decisions were still pending. Progress now tracks decided candidates
  as its own determinate measure and shows resolver operations and policy passes separately.
- **Cargo constraint widening no longer rewrites an already-widened requirement.** A requirement
  that already carries the normalized target constraint is reported unchanged instead of counting
  as an edit, so a repeated run stops rewriting the same manifest — and a member match that needed
  no change no longer falls through to the workspace-root fallback and widened a root declaration
  the member never inherits from.

## v0.0.13

- **npm-family upgrades respect the registry's `latest` dist-tag.** A stable release published
  above the maintainer's own `latest` pointer (a premature or abandoned major kept above a
  continuing line) is held with `dist-tag latest <version>` rather than proposed, since it is not
  what a default `npm install` resolves to. A project already pinned above the tag is unaffected,
  and `--no-respect-dist-tags` (config `respect-dist-tags = false`) is the deliberate opt-out —
  the right choice for a private registry or mirror whose tags diverge from the public one.
- **npm-family upgrades respect recorded peer contracts.** A target a still-present dependent's
  `peerDependencies` range excludes is reported `blocked`/`peer_held` naming the dependent instead
  of adoptable: pnpm's resolver only warns on that break and npm commits it under relaxed
  enforcement such as `legacy-peer-deps`. On pnpm both packages can move in one run — the joint
  move is the whole-graph resolve's decision, and a landing that provably breaks a contract between
  workspace-declared packages is rejected and rolled back. `peerDependencies` is never rewritten by
  constraint widening, `--rewrite` included: that range is a contract published to consumers, not a
  declaration of what the package installs.

## v0.0.12

- Add tool-qualified package selectors such as `[tool.uv.package.glob]` and package-only
  `max-major` ceilings.
- Respect explicit manifest `<`/`<=` upper bounds during major upgrades; `--rewrite` is the
  deliberate escape hatch for crossing and rewriting them.
- Report declared-bound and `max-major` holds in terminal and JSON output.
- Reject `exclude-folders` and `exclude-packages` under package, registry, and project selectors.
  Earlier versions accepted these misplaced keys but silently ignored them; exclusion lists belong
  under `[tool.*]`, `[global]`, or a command table.
