# TUI output that could read better: a polish pass over the formatters

2027-01-01

Owner ask (2027-01-01): "look at any other output that looks not as good as it
could be and add it to our backlog of ux fixes" — alongside the background-row
layout item (`tui-background-rows-layout.md`) and the tool-line/question-page
item (`tui-tool-lines-and-questions.md`), the spots seen reading the formatters:

- **Absolute home paths everywhere.** Watch labels, background notices and
  several tool/notice lines print `/home/<user>/…` verbatim
  (`BackgroundTask.label` carries the whole command; `worker.rs`'s "Started
  background task #N (label) …" repeats it). Shorten `$HOME` to `~` on display
  (the same way the status bar shows the folder basename), keeping the full path
  in the detail view.
- **Watch/background notices are a paragraph.**
  `Started background task #N (label) — it runs concurrently in the background. Use …`
  and the watch-run footline (`[watch #N is still listening …]`) are long
  sentences in the transcript; a terse one-line notice with the actionable verb
  (how to open, stop or list it) would scan better.
- **One-line JSON as output.** Watch runs and some tool results drop raw JSON
  objects into transcript lines and panel previews; a compacted/pretty or
  key-summary rendering (or at least whitespace-collapsed, muted preview) would
  read far better. Peer messages have the same problem — see
  `peer-message-summary-lines.md`.
- **`/background` list and `/status` fields** mix
  `#3 [task#4 (reviewer)] watch: cargo test — running` into one sentence;
  column-align id, owner, label and state.
- **Error/notice lines** embed the whole command or path with no truncation
  strategy; check the longest lines a user sees (guardrail, failure notices,
  "saved to …" lines) at an 80-column terminal.

## What it would take

Walk the transcript and panel formatters with a real session on an 80-column
terminal, fix them one slice at a time (shared display helpers: `~` shortening,
one-line summary, muted preview), keeping the full text in the opened detail.
