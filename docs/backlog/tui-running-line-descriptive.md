# The running-turn line only says "writing / running tools / waiting"

2027-01-01

Owner request (2027-01-01): the status line the transcript shows while a turn
runs should be **more descriptive**, so the user can see what is actually
happening — including what runs in the background.

Today `working_line` (`crates/hrdr-tui/src/ui/panels.rs`) renders one row:
` {spinner} {named|bare} · {time}{hint}`, where the text is only one of three
phrases — `waiting for <model>` / `waiting`, `writing`, or `running tools` (when
`pane.turn.tools_running > 0`, with no count and no name) — plus
` · Esc Esc to stop` on the main pane. It falls back to the bare phrase and then
truncates as the width shrinks.

## What it would take

- **Say what the tool is doing.** When tools run, name them: the current call's
  one-line summary (reuse the tool-line renderer: `shell: cargo test -p hrdr`,
  `edit src/lib.rs`, `grep "pattern" in crates/`) and the count when several run
  (`running tools (2): shell: cargo nextest…`), instead of the generic phrase.
- **Show the model's phase honestly**: `waiting for <model>` before the first
  token, `writing` while streaming; `thinking` when reasoning is streaming if
  distinguishable from the model metadata.
- **Show background work while the agent waits on it**: when background
  commands/watches/sub-agents are running but no local tool is, say so (e.g.
  `waiting on 3 background: 2 shells, 1 watch` / `2 sub-agents running`), from
  the same `running_background_commands`/registry sources the background panel
  and agent list use.
- Keep the row one line and the existing width ladder: the descriptive part
  shortens first (name → kind → bare phrase) so the spinner, elapsed time and
  Esc hint survive, and nothing wraps or shifts the layout.
- Tests at fixed widths for each phase (waiting/writing/tool named + count/
  background-only) with the exact rendered string and the truncation ladder.

## Where the data comes from

`hrdr_agent::TurnStats` on the pane (`tools_running`, `round_has_streamed`,
`started`, streaming counters), the live tool calls the transcript already
renders (`ui/tool_render.rs`, the running `Entry`/tool events), and
`app.running_background_commands()` / the sub-agent registry for the background
counts.
