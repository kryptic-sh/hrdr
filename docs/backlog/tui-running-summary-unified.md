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

**Evidence:** `crates/hrdr-tui/src/ui/panels.rs:530-640`,
`crates/hrdr-tui/src/ui/working_line.rs:14-41`,
`crates/hrdr-transcript/src/activity.rs:129-250`.
