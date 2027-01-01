# The running-turn line only says "writing / running tools / waiting"

2027-01-01

Owner request (2027-01-01): the status line the transcript shows while a turn
runs should be **more descriptive**, so the user can see what is actually
happening while the activity summary line is **collapsed** (not expanded) — the
collapsed summary hides the running tool call's detail, so the working line is
the only place it shows.

Today `working_line` (`crates/hrdr-tui/src/ui/panels.rs`) renders one row:
` {spinner} {named|bare} · {time}{hint}`, where the text is only one of three
phrases — `waiting for <model>` / `waiting`, `writing`, or `running tools` (when
`pane.turn.tools_running > 0`, with no count and no name) — plus
` · Esc Esc to stop` on the main pane. It falls back to the bare phrase and then
truncates as the width shrinks.

## What it would take

- **Use the tool call's own description.** A `shell` call carries a required
  `description` ("a few words saying what the command does"); show that text as
  what is running (`running "run the session tests"`, or its short phrase)
  rather than the raw command; tools without a description argument (`edit`,
  `read`, `grep`, …) fall back to the tool-line renderer's one-line summary
  (`editing src/lib.rs`, `reading src/main.rs`, `grepping "pattern"`). With
  several running, name the newest and count them
  (`running 2 tools: "run the session tests"`).
- **Better English for the phases** than the bare words: e.g.
  `waiting for <model>…` before the first token, `writing…` while streaming,
  `thinking…` when reasoning is streaming (if distinguishable from the model
  metadata), `running <description>` when a tool runs — short, sentence-like, no
  terse fragments.
- Keep the row one line and the existing width ladder: the descriptive part
  shortens first (name → kind → bare phrase) so the spinner, elapsed time and
  Esc hint survive, and nothing wraps or shifts the layout.
- Tests at fixed widths for each phase (waiting/writing/tool named + count) with
  the exact rendered string and the truncation ladder.

## Where the data comes from

`hrdr_agent::TurnStats` on the pane (`tools_running`, `round_has_streamed`,
`started`, streaming counters) and the live tool calls the transcript already
renders (`ui/tool_render.rs`, the running `Entry`/tool events).
