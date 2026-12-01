#!/usr/bin/env bash
# Render the README's screenshot from the documentation site's terminal captures.
#
# scripts/terminals.sh captures cooldown's real, colored output against the committed
# examples/polyglot/cargo workspace into docs/assets/terminals/<name>.ansi; this script draws the
# `hero` capture, the landing page's picture, as an image with ghost-shot
# (https://github.com/romnn/ghost-shot), so the README and the site show the same run. Run
# `task docs:screenshots`, which captures first.
#
# Every shot is drawn twice, so the README can follow the reader's color scheme through `<picture>`:
# docs/screenshots/<name>.png in a dark terminal theme and <name>-light.png in a light one. They are
# the terminal themes the site shows captures in.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
captures="$repo/docs/assets/terminals"
out="$repo/docs/screenshots"

command -v ghost-shot >/dev/null || { echo "ghost-shot not found — run 'mise install'" >&2; exit 1; }
mkdir -p "$out"

# TODO: draw with recto's own terminal theme files once hugo-recto ships them, found from docs/ with
# `go list -m -f '{{.Dir}}' github.com/romnn/hugo-recto`. Until then the light image uses Ghostty's
# plain Ayu Light, without the deeper red and yellow the site uses, so it differs slightly from it.
for name in hero; do
  ghost-shot "$captures/$name.ansi" -o "$out/$name.png" \
    --theme dark="GitHub Dark High Contrast" --theme light="Ayu Light" \
    --window --border.radius 8
  echo "wrote $out/$name.png and $out/$name-light.png"
done
