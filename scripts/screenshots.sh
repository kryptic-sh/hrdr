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
#   3. builds the `hrdr` binary and, for each terminal scene, starts
#      scripts/demo-model-server.mjs — the scripted model the binary talks to —
#      and runs its vhs tape (scripts/tui.tape, scripts/sub-agents.tape) in a
#      real terminal, against a throwaway demo home and project;
#   4. writes docs/images/tui.png and docs/images/sub-agents.png from the vhs
#      captures.
#
# Needs cargo, node and npm, the hub's node_modules (`npm ci` in
# crates/hrdr-agent/web/hub) with Playwright's Chromium (`npx playwright
# install chromium` there), vhs with ffmpeg, and Hack Nerd Font Mono installed
# for fontconfig. It checks for each of them first and stops with a message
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
need vhs "— install vhs (github.com/charmbracelet/vhs) and re-run."
need ffmpeg "— install ffmpeg (vhs records through it) and re-run."

# Without the font vhs falls back silently and every glyph in the captures
# misses its icons. grep reads all of fc-list (no -q), so pipefail sees no
# SIGPIPE from it. fc-list comes with fontconfig, which a macOS host with the
# font installed through Font Book may not have, so its absence is a warning.
if command -v fc-list >/dev/null 2>&1; then
  if ! fc-list | grep "Hack Nerd Font Mono" >/dev/null; then
    echo "screenshots: Hack Nerd Font Mono is not installed for fontconfig" >&2
    exit 1
  fi
else
  echo "screenshots: warning: fc-list not found — cannot check for Hack Nerd Font Mono" >&2
fi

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
server_pid=
cleanup() {
  if [ -n "$server_pid" ]; then
    kill "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
  fi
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

echo "==> terminal UI: building hrdr"
# Cargo names the built executable in its JSON output, the one answer that
# follows build.target, the host triple, CARGO_TARGET_DIR and `.exe`.
binary=$(cargo build --locked --quiet --message-format=json-render-diagnostics \
  --manifest-path "$ROOT/Cargo.toml" -p hrdr |
  sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n 1)
if [ -z "$binary" ]; then
  echo "screenshots: cargo build reported no hrdr executable" >&2
  exit 1
fi

# One terminal scene: an isolated home (so the real ~/.config, sessions and
# trust store are never touched), a demo project under it — whose basename
# names the session and which the header shows as `~/<name>` — the scripted
# model server, and the scene's vhs tape.
capture_scene() {
  local scene=$1 dir=$2 tape=$3
  local home="$scratch/home-$scene"
  local project="$home/$dir"
  local runtime="$scratch/runtime"
  local port_file="$scratch/port-$scene"

  mkdir -p "$home/hrdr" "$project/tests" "$runtime"
  chmod 700 "$runtime"

  node "$ROOT/scripts/demo-model-server.mjs" "$scene" "$port_file" &
  server_pid=$!
  local tries=0
  while [ ! -s "$port_file" ]; do
    tries=$((tries + 1))
    if [ "$tries" -gt 100 ]; then
      echo "screenshots: demo model server for $scene did not start" >&2
      exit 1
    fi
    sleep 0.1
  done
  local port
  port=$(cat "$port_file")

  cat >"$home/hrdr/config.toml" <<EOF
model = "mock://mock-model"

[providers.mock]
base_url = "http://127.0.0.1:$port/v1"
context_window = 200000
EOF
  # The demo project's failing test: the scene's shell command runs it.
  cat >"$project/tests/retry_backoff.test.sh" <<'EOF'
#!/bin/sh
# The retry backoff test: the first retry must wait out the base delay.
echo 'running 2 tests'
echo 'test backoff_scales_with_attempt ... ok'
echo 'test first_retry_waits ... FAILED'
echo
echo 'failures:'
echo
echo '---- first_retry_waits stdout ----'
echo 'assertion `left == right` failed'
echo '  left: 0ms'
echo ' right: 100ms'
echo
echo 'test result: FAILED. 1 passed; 1 failed'
exit 1
EOF

  (
    cd "$ROOT" &&
      HOME="$home" \
        USERPROFILE="$home" \
        APPDATA="$home" \
        LOCALAPPDATA="$home" \
        XDG_CONFIG_HOME="$home" \
        XDG_DATA_HOME="$home" \
        XDG_STATE_HOME="$home" \
        XDG_CACHE_HOME="$home/.cache" \
        XDG_RUNTIME_DIR="$runtime" \
        HRDR_BIN="$binary" \
        HRDR_DEMO_PROJECT="$project" \
        vhs "$tape"
  )

  kill "$server_pid" 2>/dev/null || true
  wait "$server_pid" 2>/dev/null || true
  server_pid=
}

echo "==> terminal UI: docs/images/tui.png"
capture_scene tui fix-retry-backoff "$ROOT/scripts/tui.tape"
echo "==> terminal UI: docs/images/sub-agents.png"
capture_scene sub-agents retry-backoff-fix "$ROOT/scripts/sub-agents.tape"

echo "==> done: docs/images/hub.png, docs/images/tui.png, docs/images/sub-agents.png"
