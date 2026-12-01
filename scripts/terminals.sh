#!/usr/bin/env bash
# Capture cooldown's colored output for the documentation site. Runs on Linux, since it needs
# util-linux's `script`.
#
# Each capture is the real output of `cooldown` against the committed examples/polyglot/cargo
# workspace, written as the raw session to docs/assets/terminals/<name>.ansi: a `$ cooldown …` line,
# then what it printed with its color escapes. A page shows it with {{< terminal "<name>" >}}, and
# illumine colors it on the built site. scripts/screenshots.sh renders the README's screenshots
# from the same workspace.
#
# The captures are committed, so the site builds without running this; run it (`task
# docs:terminals`) after a change to cooldown's output or to the example, and commit the result.
#
# Regenerating changes nothing until cooldown's output does:
#   * `--now <date>` pins cooldown's evaluation clock to a fixed instant (a debug-build-only flag) so
#     the age/window countdowns don't drift as the wall clock and the registry move on — which is
#     why we build and run the DEBUG binary, not `--release`. The example's Cargo.lock and
#     cooldown.toml are tuned so one `outdated` run lands on every status.
#   * `--color always` forces color, whatever the environment says.
#   * `--no-progress` drops the progress display, whose redraws are not plain color escapes, so
#     only the final report is captured.
#   * The throwaway copy's absolute path is rewritten to `.`; cooldown prints no durations.
# Each shot runs in a throwaway, freshly `git init`ed copy of the example so it is its own repo
# root and the project renders as `.` rather than a temp path.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cooldown="$repo/target/debug/cooldown"
examples="$repo/examples/polyglot"
out="$repo/docs/assets/terminals"

# The fixed "as-of" instant the captures are evaluated at. Bump it (and re-pick the example pins in
# Cargo.lock / cooldown.toml if a registry has moved on) when regenerating.
now="2026-06-22"

# Always (re)build the debug binary: it is what every dev/test run produces, so a
# guard could pick up a stale one built before `--now` existed and the per-shot
# `--now` would error. A no-op `cargo build` when already current is cheap.
cargo build --bin cooldown --manifest-path "$repo/Cargo.toml"
mkdir -p "$out"

# Capture one session. Usage: shoot <name> <example-subdir> <exit-code> <cooldown args...>
#
# The throwaway dir's absolute path (`$work`) leaks into `explain`/`config`, which
# print the cooldown.toml's location — rewrite it back to `.` so the committed
# capture is deterministic (the random mktemp name would otherwise churn every run).
# `pwd -P` spells the path as cooldown prints it, with any symlink resolved.
#
# Each shot names the exit code it must end with, and its output must report no
# error: `outdated` and `explain` report some, such as a stale lock or a failed
# lookup, and still exit 0. `reports_error` (below) reads the three forms they take.
# Anything else fails the run rather than being rendered.
# Whether the ANSI-free report on stdin reports an error: an `error [...]`
# diagnostic, a non-zero `N errors` tally in a summary line, or an `error` verdict.
reports_error() {
  grep -Eq '^error \[|(^|[ ·])[1-9][0-9]* errors?( |$)|^verdict: .*\berror\b'
}

shoot() {
  local name="$1" sub="$2" expected="$3"; shift 3
  local work; work="$(cd "$(mktemp -d)" && pwd -P)"
  cp -r "$examples/$sub/." "$work/"
  git init -q "$work" # its own repo root → project renders as "." (not the temp path)
  # cooldown fits its tables to the terminal, so it runs in one `$cols` wide (82 unless the caller
  # sets it): as many columns as a code block on the site shows without scrolling in a
  # 1280-pixel-wide browser. `script` (util-linux) gives it that terminal and passes on its exit
  # code; the terminal ends lines with CRLF, which `tr` turns back into LF.
  local status=0 output
  output="$(cd "$work" && COOLDOWN_NO_TRACE=true script -qec \
    "stty cols ${cols:-82} rows 50; $(printf '%q ' "$cooldown" "$@") --now $now --color always --no-progress" \
    /dev/null | tr -d '\r')" || status=$?
  rm -rf "$work"
  local plain; plain="$(sed 's/\x1b\[[0-9;]*m//g' <<<"$output")"
  if ((status != expected)) || reports_error <<<"$plain"; then
    printf '%s\n' "$output" >&2
    echo "cooldown $* exited $status (expected $expected) or reported an error; not writing $out/$name.ansi" >&2
    exit 1
  fi
  {
    printf '$ cooldown %s\n' "$*"
    printf '%s\n' "$output"
  } | sed "s#$work#.#g" > "$out/$name.ansi"
  echo "wrote $out/$name.ansi"
}

# The cargo example is tuned so one `outdated` run lands on every status —
# adoptable, in cooldown, exempt, held, and up-to-date. `--countdown soonest`
# makes the `log` row count down to the next intermediate version to unlock.
shoot outdated cargo 0 outdated --tool cargo --countdown soonest

# The same run 110 columns wide, as wide as the landing page shows it, so its cells stay on one or
# two lines: the picture of the landing page and of the README (scripts/screenshots.sh).
cols=110 shoot hero cargo 0 outdated --tool cargo --countdown soonest

# The upgrade plan (dry run) — cross-major bumps included via --major.
shoot upgrade cargo 0 upgrade --tool cargo --major --dry-run

# The CI gate over the resolved graph.
shoot check cargo 0 check --tool cargo

# The same gate failing: a 30-day window makes four of the example's transitives too fresh.
shoot check-violation cargo 1 check --tool cargo --min-age 30d

# Why a package has the window it has — every layer and rule that applied.
# `itertools` is exempt via `allow`, so its derivation shows the exemption zeroing
# the window on top of the default layers.
shoot explain cargo 0 explain itertools --tool cargo

# The fully-resolved config, with the origin of each value.
shoot config cargo 0 config --tool cargo
