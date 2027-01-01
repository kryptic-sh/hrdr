# vhs tape for scripts/screenshots.sh: docs/images/tui.png — the terminal UI
# explaining a failing test, captured from the real `hrdr` binary in a scripted
# demo session. The script exports HRDR_BIN and HRDR_DEMO_PROJECT, and runs
# this tape in an isolated home whose config points the `mock` provider at
# scripts/demo-model-server.mjs.
Set Shell bash
Set FontFamily "Hack Nerd Font Mono"
Set FontSize 16
Set Width 1280
Set Height 1200
Set Padding 24
Set Theme "TokyoNight"

Hide
Type `clear; cd "$HRDR_DEMO_PROJECT" && "$HRDR_BIN" --trust --yolo --color always`
Enter
Wait+Screen@30s /cwd +~\//
Show
# `/verbose` expands every tool body, so the scene shows the shell card open
# without a click.
Type "/verbose"
Sleep 400ms
Enter
Sleep 300ms
Type "The retry backoff test fails intermittently on CI. Find the cause."
Sleep 300ms
Enter
Wait+Screen@30s /Ran 1 command/
Wait+Screen@30s /retries wait/
# Let the first-save toast fade before the capture.
Sleep 3s
Screenshot docs/images/tui.png
Ctrl+Q
Sleep 300ms
