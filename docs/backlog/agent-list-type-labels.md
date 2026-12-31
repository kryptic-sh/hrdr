# Agent list shows each agent's name without its type

2026-12-31.

**Open:** the left agent switcher (`subagent_lines` in
`crates/hrdr-tui/src/ui/panels.rs`, `Pane::title()` in
`crates/hrdr-agent/src/pane.rs`, `PaneRow` in `crates/hrdr-app/src/pane.rs`)
shows only a marker and the name: `main` for the session's agent, and the task
description for each sub-agent. The owner wants each row to also show the
agent's type next to its name, and the main agent to show its type as well.

**What it takes:** carry the agent type/profile into the pane switcher row,
render it beside the name, decide what type the main agent shows (including a
main agent launched with a profile), and cover the switcher rendering and pane
view-model with tests; update the docs/changelog that describe the list.
