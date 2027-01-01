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

**Design (refined by the owner, 2027-01-02)**

Two elements, each with one job:

- **The turn status** — the existing working line (`loader_line` /
  `working_phrases`): one animated line, a simple status of what the turn is
  doing (`waiting for <model>…`, `running "…"`, `thinking…`, `writing…`, retry
  countdowns, compaction), with the Esc Esc hint to stop the running turn. It
  stays as it is (and sits above the queued prompts from
  [tui-working-status-above-queued](tui-working-status-above-queued.md)). Name
  it _turn status_ in `docs/tui.md` and the code comments. `/verbose` statistics
  rows stay as today.
- **The summary line** — becomes dynamic, with two display modes:
  1. **Closed** (the section has settled, or is not the one being updated): the
     list of what happened in that summary block, as today —
     `Thought for 3s · agent_release 2 · todo_update 1 · memory_view 1`.
  2. **Updating** (the summary group is currently being updated): the same
     settled list, followed by the latest in-flight item described in more
     detail in the present tense —
     `Thought for 3s · agent_release 2 · todo_update 1 · memory_view 1 · Editing a memory…`
     — and when that item finishes, its past-tense count replaces the live tail:
     `… · memory_view 1 · memory_edit 1`.

So the summary line itself carries the "what is it doing right now" detail in
the section being updated, and folds back to the plain list when it settles. The
turn status remains the one animated bottom line; the summary line need not
animate (it may show the in-flight tail in the accent colour, settled counts
muted).

**What it would take:** the summary model has to expose the in-flight tail of a
section (the running member and a present-tense label for it): today
`hrdr_transcript::activity`'s `ActivitySummary` counts settled members only
(`has_settled_members`, `ActivityToolCount::text()` past-tense counts). Add a
present-tense phrasing for the running item (e.g. from `tool_action`, like
`memory_edit` → `Editing a memory…`, `shell` → `Running <command>…`, a thought →
`Thinking…`) and render it as the summary line's last segment
(`crates/hrdr-tui/src/ui/tool_group.rs` `summary_lines`) when the section is
being updated. Keep `ActivitySummary` deterministic (no clock, no animation);
the live tail is a separate field on the section view. The hub PWA is out of
scope for this slice. Update `docs/tui.md` and `docs/transcript-core.md`, and
add tests for both display modes (updating → the live tail shown; the item
settling → the live tail replaced by its count; a closed section → the plain
list). Extend the golden parity fixtures only if the core model changes.

**Evidence:** `crates/hrdr-tui/src/ui/panels.rs:530-640`,
`crates/hrdr-tui/src/ui/working_line.rs:14-41`,
`crates/hrdr-tui/src/ui/tool_group.rs:60-270`,
`crates/hrdr-transcript/src/activity.rs:95-200`.
