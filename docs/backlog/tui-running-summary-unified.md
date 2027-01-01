# The running summary is separate from the activity summary blocks

2027-01-02, owner request. Agreed design (owner, 2027-01-02): implement before
the next rebirth, then refine from there.

**Open:** while a turn runs, the TUI shows the working line (spinner, what the
turn is doing — `waiting for <model>…`, `running "…"`, `thinking…` — the turn's
wall time, or the `/verbose` statistics rows) as a row of its own, while the
activity summary blocks (`Thought · read 1 file`, expandable into their members)
appear only once a section has settled (`docs/transcript-core.md`,
`hrdr_transcript::activity`). The running summary should be unified with the
summary blocks instead: the TUI only (the hub PWA keeps its current behaviour),
with `/verbose` statistics rows and compaction/retry rows kept as they are
today.

**Design**

- While a turn runs, the section in progress's summary block is listed
  automatically:
  `· read 2 files · running shell "run the session tests" · 12.3s` — the running
  part in the accent colour with the spinner on the summary mark (same pulse
  tick the working row uses today), settled counts muted. When the member
  finishes, its row becomes a settled ✓ row and its counts join the settled
  summary; when the section settles, the block folds back to today's
  `✓ Thought · read 2 files`.
- The summary line carries a present-tense tail even when folded (settled
  summary first, then `now: <what the running member is doing>`), so folding
  never hides what is happening now.
- When no member is running (waiting for the model, thinking, writing), the
  block's mark is the spinner and the tail names that phase — the live block
  exists from turn start, and the separate working line is gone for those phases
  too (retry countdowns and compaction keep their own rows).
- One moving thing on screen: the spinner lives only on the live block (summary
  mark and running member row); everything settled is muted.
- Auto-expand lists the running member plus its immediate predecessors (say the
  last 2–3 members, then `… N more`), so a long section does not churn the
  screen row by row as members land.
- Respect the user's choice: if they clicked the summary open, do not auto-fold
  it at settle; only auto-fold what was auto-expanded. A failed member keeps its
  row in the error colour and the block stays listed until the turn ends.
- The live block sits at the top of the live area, above the queued prompts
  ([tui-working-status-above-queued](tui-working-status-above-queued.md)). The
  running member row stays clickable to open its live output tail (the existing
  activity member mechanics).
- Model note: `ActivitySummary` deliberately never animates and never reads the
  wall clock, and the golden parity fixtures pin that. The live state is a
  separate field on the section view (running member index + phase; the elapsed
  time is TUI-side), not animation or timing folded into `ActivitySummary`.

**What it would take:** `hrdr_transcript::activity` (or the TUI's section view)
must expose the in-flight tail: the running member index and the current phase;
`crates/hrdr-tui/src/ui/tool_group.rs` (`summary_lines`,
`activity_member_row_block`), `crates/hrdr-tui/src/ui/assembly.rs`
(`ActivitySectionState` handling) and `crates/hrdr-tui/src/ui/panels.rs`
(`loader_line`) carry the rendering change;
`crates/hrdr-tui/src/ui/working_line.rs` provides the phases folded into the
summary tail. `docs/tui.md` and `docs/transcript-core.md` updated, tests for the
live block, auto-list, folded tail, pin-on-click and failure-stays-listed.

**Evidence:** `crates/hrdr-tui/src/ui/panels.rs:530-640`,
`crates/hrdr-tui/src/ui/working_line.rs:14-41`,
`crates/hrdr-tui/src/ui/tool_group.rs:60-270`,
`crates/hrdr-transcript/src/activity.rs:129-250`.
