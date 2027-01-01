# The TUI screenshots should come from VHS, not an HTML renderer

_2027-01-02_, owner correction: the earlier TUI captures were made with VHS
(charmbracelet/vhs) in a real terminal; the new `scripts/screenshots.sh` renders
the captured frame through HTML/CSS cells in Chromium
(`scripts/render-tui-screenshot.mjs` + the ignored `screenshots` tests in
`crates/hrdr-tui/src/app/e2e/screenshots.rs`), and the owner finds the result
uglier than the old captures.

**Open:** replace the terminal-UI capture with VHS tapes driving the real `hrdr`
binary in a scripted demo session — the shape hudr already uses
(`hudr/scripts/screenshots.tape` + `hudr/scripts/screenshots.sh`:
`Set FontFamily "Hack Nerd Font Mono"`, `Width 1280`, `Theme TokyoNight`,
`Hide`/ `Show`, `Screenshot`). `vhs` 2.0.1 is installed (`/usr/sbin/vhs`) and
runs here (verified with a test tape).

**What it would take:**

- a demo model the binary can talk to outside a Rust test: the tests' mock
  server is `#[cfg(test)]` in `hrdr-agent`, so the tape script needs a small
  local scripted SSE server (or a test-only binary) plus a temp home/config with
  `[providers.mock] base_url = …` as `apps/hrdr/tests/common/mod.rs` does;
- two tapes (the failing-test demo and the sub-agents/to-do demo) run by
  `scripts/screenshots.sh`, writing `docs/images/tui.png` and
  `docs/images/sub-agents.png`;
- drop `scripts/render-tui-screenshot.mjs` and the frame-JSON capture path in
  `crates/hrdr-tui/src/app/e2e/screenshots.rs` (and its `MockReply` addition if
  nothing else uses it);
- keep the hub capture on its existing Playwright `scripts/screenshot.mjs`;
- `docs/screenshots.md` and `AGENTS.md` say how the TUI captures are made and
  what the script needs (vhs, ffmpeg, Hack Nerd Font Mono).

**Evidence:** owner message 2027-01-02 ("those were generated with a tool, I
forget the name, vh something"); `~/Projects/kryptic-sh/hudr/scripts/`
(`screenshots.tape`, `screenshots.sh`); `docs/screenshots.md` "Refreshing all
three".
