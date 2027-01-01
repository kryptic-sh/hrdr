# vhs tape for scripts/screenshots.sh: docs/images/sub-agents.png — a to-do list
# and two sub-agents working in parallel, captured from the real `hrdr` binary
# in a scripted demo session. The script exports HRDR_BIN and
# HRDR_DEMO_PROJECT, and runs this tape in an isolated home whose config points
# the `mock` provider at scripts/demo-model-server.mjs.
Set Shell bash
Set FontFamily "Hack Nerd Font Mono"
Set FontSize 16
Set Width 1280
Set Height 1010
Set Padding 24
Set Theme "TokyoNight"

Hide
Type `clear; cd "$HRDR_DEMO_PROJECT" && "$HRDR_BIN" --trust --yolo --color always`
Enter
Wait+Screen@30s /cwd +~\//
Show
Type "Split the retry fix: run the tests and review the module in parallel."
Sleep 300ms
Enter
Wait+Screen@30s /fold their reports/
Wait+Screen@10s /coder · run the retry tests/
Wait+Screen@10s /reviewer · review the retry module/
# Let the first-save toast fade before the capture.
Sleep 3s
Screenshot docs/images/sub-agents.png
Ctrl+Q
Sleep 300ms
