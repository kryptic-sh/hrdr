#!/usr/bin/env bash
# Refresh the three documentation screenshots in one go:
#
#   docs/images/hub.png         the hub PWA (crates/hrdr-agent/web/hub)
#   docs/images/tui.png         the terminal UI explaining a failing test
#   docs/images/sub-agents.png  a to-do list and two sub-agents working
#
# Usage: scripts/screenshots.sh   (from anywhere in the checkout)
#
# What it does:
#   1. rebuilds the hub PWA's checked-in dist/ when `npm run check:build` says
#      it is stale (commit the rebuilt dist with the new image);
#   2. runs the hub capture: crates/hrdr-agent/web/hub/scripts/screenshot.mjs;
#   3. runs hrdr-tui's two ignored `screenshots` tests, which drive the real TUI
#      against a scripted mock model at a fixed terminal size and write the
#      styled screens to a scratch directory;
#   4. paints those screens into PNGs with scripts/render-tui-screenshot.mjs,
#      which lays the rows out in a monospace font and screenshots them with the
#      hub's Playwright Chromium.
#
# Needs cargo, node and npm, the hub's node_modules (`npm ci` in
# crates/hrdr-agent/web/hub) and Playwright's Chromium (`npx playwright install
# chromium` there). It checks for each of them first and stops with a message
# naming the one that is missing.
set -euo pipefail

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
HUB="$ROOT/crates/hrdr-agent/web/hub"
CACHE=${XDG_CACHE_HOME:-$HOME/.cache}

need() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "screenshots: $1 is not on PATH ${2:-}" >&2
    exit 1
  fi
}
need node "— install Node.js and re-run."
need npm "— install Node.js (which ships npm) and re-run."
need cargo "— install Rust (https://rustup.rs) and re-run."

if [ ! -d "$HUB/node_modules" ]; then
  echo "screenshots: the hub's node_modules is missing — run:" >&2
  echo "  cd crates/hrdr-agent/web/hub && npm ci && npx playwright install chromium" >&2
  exit 1
fi

# Playwright names its browser binary itself, so ask it rather than guessing at
# the cache layout: a layout that moved would turn this check into a false fail.
if ! (cd "$HUB" && node -e '
  const fs = require("node:fs");
  const { chromium } = require("@playwright/test");
  process.exit(fs.existsSync(chromium.executablePath()) ? 0 : 1);
' >/dev/null 2>&1); then
  echo "screenshots: Playwright's Chromium is not installed — run:" >&2
  echo "  cd crates/hrdr-agent/web/hub && npx playwright install chromium" >&2
  exit 1
fi

# Scratch under the user cache, never /tmp (a tmpfs that takes RAM from every
# session), and removed on the way out whatever happens.
mkdir -p "$CACHE"
scratch=$(mktemp -d "$CACHE/hrdr-screenshots.XXXXXX")
cleanup() {
  # Only the directory this run minted, and only while it still has the name
  # mktemp gave it.
  case "$scratch" in
    "$CACHE"/hrdr-screenshots.*) rm -rf -- "$scratch" ;;
  esac
}
trap cleanup EXIT HUP INT TERM

echo "==> hub PWA: docs/images/hub.png"
if ! (cd "$HUB" && npm run --silent check:build); then
  echo "    dist/ is stale — rebuilding it (commit the rebuilt dist with the image)"
  (cd "$HUB" && npm run --silent build)
fi
(cd "$HUB" && node scripts/screenshot.mjs)

echo "==> terminal UI: docs/images/tui.png and docs/images/sub-agents.png"
# The capture tests print the plain-text screen they rendered, so the output
# says what each image shows.
(
  cd "$ROOT" &&
    HRDR_SCREENSHOT_DIR="$scratch" \
      cargo test --locked -p hrdr-tui --lib screenshots -- --ignored --nocapture
)

node "$ROOT/scripts/render-tui-screenshot.mjs" "$scratch/tui.json" "$ROOT/docs/images/tui.png"
node "$ROOT/scripts/render-tui-screenshot.mjs" \
  "$scratch/sub-agents.json" "$ROOT/docs/images/sub-agents.png"

echo "==> done: docs/images/hub.png, docs/images/tui.png, docs/images/sub-agents.png"
