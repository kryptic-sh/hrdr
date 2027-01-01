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

**Look and feel (decided by the assistant at the owner's request, 2027-01-02)**

- **Summary line, mode 1 (closed / settled):** the settled mark (`✓` success,
  `✗` error, `·` nothing settled yet) then the muted past-tense counts in plain
  English, each segment capitalised as its own statement, joined with `·` — the
  dots themselves in `theme.faint`, so they sit back while the words carry
  (assistant's pick, 2027-01-02: the thin mid-dot is hrdr's existing separator —
  `✓ 0.0s · 5 tokens`, `▸ thinking — … · 1.2s` — so the summary reads as the
  same instrument line, and it stays lighter than `•` or `│`, which would add
  weight or compete with the status bar's bars):
  `✓ Thought for 1m13s · Ran 4 commands · Read 6 files · Updated 1 memory · Created 2 memories`.
  Capitalisation is per segment (first word, as `ActivityToolCount::text()` and
  `ActivitySummary::sections()` produce them); the turn status's own phrases
  stay lowercase mid-sentence (`running a command`, `waiting for <model>…`).
- **Summary line, mode 2 (updating):** the same settled part, then one extra
  final segment for the in-flight member, in `theme.accent` **bold**, introduced
  by `▸` and ending in `…`, after the same `·` separator:
  `✓ Thought for 1m13s · Ran 4 commands · Read 6 files · Updated 1 memory · ▸ Editing a memory…`
  When that member settles the live segment is replaced by its past-tense count
  in the muted settled style: `… · Updated 1 memory · Read 1 memory` /
  `… · Updated 2 memories`. Mode 2 shows only when a member is actually in
  flight (a running tool or a streaming thought); while the turn is only waiting
  for the model or writing text with no member in flight the summary stays in
  mode 1 — the turn status row says `waiting for <model>…` there. The summary
  joiner lives in `ActivitySummary::text()` (`activity.rs:180`) and in the TUI's
  packing of the summary rows (`pack_loader_segments` joins with `·`, shared
  with the turn status stats). The summary keeps `·` too, so the packer needs no
  new joiner — only the summary's own spans give the dots the faint colour (the
  turn status stats keep theirs as today).
- **Settled counts read as English for every built-in tool** (owner,
  2027-01-02): today `hrdr_transcript::activity::ActivityToolCount::text()`
  falls back to `{name} {count}` (`memory_write 1`, `todo_update 1`,
  `agent_release 2`) for every tool `tool_action` does not name. Extend
  `tool_action` (`crates/hrdr-transcript/src/activity.rs:590`) to cover every
  built-in tool's name with a past-tense verb and a countable noun, so the
  counts read as English: `memory_write` → `created 1 memory`, `memory_edit` →
  `updated 1 memory`, `memory_view` → `read 1 memory`, `memory_search` →
  `searched 1 memory`, `memory_delete` → `deleted 1 memory`, `todo_list` →
  `read 1 to-do list`, `todo_create` → `created 1 to-do item`, `todo_update` →
  `updated 2 to-do items`, `goal_set` / `goal_show` / `goal_pause` /
  `goal_resume` / `goal_clear` → `set 1 goal` / `checked 1 goal` /
  `paused 1 goal` / …, `ask` → `asked 1 question`, `agent` →
  `delegated 1 sub-agent`, `agent_release` / `agent_cancel` →
  `released 1 sub-agent` / `cancelled 1 sub-agent`, `session_message` →
  `messaged 2 peers`, `session_list` → `listed 1 session`, `session_rename` →
  `renamed 1 session`, `web_fetch` → `fetched 1 page`, `web_search` →
  `searched for 1 query`, `models` / `skill` / `command` / `rebirth` / the
  `nurture_*` and `agent_*` family by the same rule. The exact phrasing is the
  coder's to make read naturally; a tool with no mapping (an MCP tool) keeps
  `{name} {count}`. The `progressive` and `noun` fields are what the live tail
  uses (`▸ Editing a memory…`), so one table serves both modes and the turn
  status. Update the core tests and the golden parity expectations that pin the
  old `{name} {count}` text.
- **The live phrase** is the shared present-tense wording the turn status
  already uses (`crates/hrdr-tui/src/ui/working_line.rs` `tool_words`, built on
  `hrdr_transcript::tool_action`'s `progressive` + `noun` and
  `hrdr_app::tool_display`'s headline), capitalised with a leading `▸` and a
  trailing `…`: a described shell call reads
  `▸ Running "run the session tests"…`, an edit `▸ Editing src/lib.rs…`, an
  unmapped tool `▸ Running <name>…` unless it gets a phrase below; a streaming
  thought reads `▸ Thinking…`.
- **Extend the phrase table** (one shared helper, so the turn status benefits
  too) with human phrasing for the common tools `tool_action` does not name:
  `memory_view` → `Reading a memory…`, `memory_write` → `Saving a memory…`,
  `memory_edit` → `Editing a memory…`, `todo_update` →
  `Updating the todo list…`, `ask` → `Asking the user…`, agent spawn →
  `Starting a sub-agent…`, `agent_release`/`agent_cancel`/`agent_usage` →
  `Managing sub-agents…`. Anything else falls back to `▸ Running <name>…`.
- **Width:** the settled segments pack first through `pack_loader_segments`; the
  live segment is always kept (never dropped) and wraps to its own row when it
  does not fit; on a row too narrow for the full phrase it truncates its tail
  rather than losing the verb.
- **Expanded (listed) summary:** the live segment stays on the summary header
  line in listed mode too, so the block's header always names the current item;
  the member rows themselves are unchanged (the running member row already wears
  the spinner and warning colour).
- **No new animation:** the summary line does not pulse; the pulse stays on the
  turn status row and the running member row's spinner as today.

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
