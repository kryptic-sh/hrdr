# The TUI draws queued messages above the working status row

2027-01-02, owner request.

**Open:** the TUI frames the transcript, then the queued prompt blocks, then the
live panel block that opens with the working status row (the loader line:
`waiting for <model>…`, `running "…"`, thinking, and so on) and the todo,
sub-agent and background panels. So a queued message reads as the newest thing
in the turn while the turn's own status sits below it. The owner wants the
status of the current running item shown **above** the queued messages: every
queued item must always sit below what the turn is doing.

**What it would take:** reorder the framed chunks so the working status row
comes before the queued prompt chunks (`crates/hrdr-tui/src/ui/mod.rs`
`draw_chunks`, `transcript_chunks` and `live_panel_chunks` in
`crates/hrdr-tui/src/ui/assembly.rs` and `crates/hrdr-tui/src/ui/panels.rs`),
keeping the separator rules between tinted blocks right in both the comfy and
compact layouts, and pin the order with a render test (a queued prompt with a
turn in flight draws the status line above it). Placement of the todo, sub-agent
and background panels relative to the queued prompts is part of the decision.

**Evidence:** `crates/hrdr-tui/src/ui/mod.rs:568-574`,
`crates/hrdr-tui/src/ui/assembly.rs:1466-1517`,
`crates/hrdr-tui/src/ui/panels.rs:781-809`.
