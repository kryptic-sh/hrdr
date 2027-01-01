# The running summary is separate from the activity summary blocks

2027-01-02, owner request.

**Open:** while a turn runs, the TUI shows the working line (spinner, what the
turn is doing — `waiting for <model>…`, `running "…"`, `thinking…` — the turn's
wall time, or the `/verbose` statistics rows) as a row of its own, while the
activity summary blocks (`Thought · read 1 file`, expandable into their members)
appear only once a section has settled (`docs/transcript-core.md`,
`hrdr_transcript::activity`). The owner wants the running summary unified with
the summary blocks: the running summary shows what is happening right now,
highlights the item currently in progress (the running command, thinking), and
is expandable so the reader can see the members being worked on now.

**What it would take:** decide where the running summary lives and what it
replaces. Today's seams: `crates/hrdr-transcript/src/activity.rs` builds
`ActivitySummary`/`ActivitySection` from settled entries only
(`has_settled_members`), the TUI renders the summary block and its members in
`crates/hrdr-tui/src/ui/assembly.rs` and `crates/hrdr-tui/src/ui/panels.rs`
(`loader_line` at `panels.rs:554` heads the live panel block; the working
phrases come from `crates/hrdr-tui/src/ui/working_line.rs` `working_phrases`).
Sharing the running summary across the TUI and the hub PWA means the core model
has to carry the in-flight member (running tool / streaming thought) rather than
only settled ones, with the golden parity fixtures
(`crates/hrdr-transcript/src/golden_parity.json`) extended to cover it.

Ordering interacts with
[the working row above queued prompts](tui-working-status-above-queued.md): the
running summary must still sit above the queued prompts.

**Options / decisions:** TUI only or both TUI and hub PWA through the shared
core; whether the running summary replaces the working line entirely (also with
`/verbose` and during compaction, which have their own loader rows) or only
while tool activity is in progress.

**Decision (owner, 2027-01-02):** TUI only, keeping `/verbose` statistics rows
and compaction/retry rows as they are today; the running summary replaces the
working line while tool activity runs. Implementation starts once
[tui-working-status-above-queued](tui-working-status-above-queued.md) has landed
(it touches the same loader/queued ordering).

**Direction (owner, 2027-01-02, proposed):** not a separate running row — the
activity summary block for the section in progress stays present while the turn
runs, with its **last item always expanded** (highlighted, with the spinner and
elapsed time) until that item finishes; once it finishes it folds into the main
(collapsed) summary block. The summary block is then the one live element: its
running member is the "what it is doing right now" view. Questions it leaves:
what the block shows before the first member starts (`waiting for <model>…`,
`thinking…`, `writing…` are phases, not members) and what happens to `/verbose`
statistics and the compaction/retry rows that use `loader_line` today.

**Evidence:** `crates/hrdr-tui/src/ui/panels.rs:530-640`,
`crates/hrdr-tui/src/ui/working_line.rs:14-41`,
`crates/hrdr-transcript/src/activity.rs:129-250`.
