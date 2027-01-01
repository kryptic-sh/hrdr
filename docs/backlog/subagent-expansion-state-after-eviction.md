# A sub-agent pane's expansion state outlives its evicted entries

2027-01-02, raised by the perf-memory-bounds review.

**Open:** `open_entries` and `tool_groups[sub_pane]` are cleaned only on
collapse (`crates/hrdr-tui/src/app/activity_list.rs:162-165`), main-pane prune
(`crates/hrdr-tui/src/app/transcript.rs:99-111`), or session switch/clear. With
the new scrollback cap evicting sub-agent pane entries
(`crates/hrdr-agent/src/pane.rs`), a sub-agent pane's evicted `EntryId`s stay in
that state (and a released `PaneId` stays too, pre-existing). Bounded by how
many entries a user expanded, so small, but it grows forever over a long
session.

**What it would take:** prune `open_entries`/`tool_groups` for entries a pane
evicted (hook the pane eviction or diff ids after `sync_panes`), and drop a
released pane's state.

**Evidence:** `crates/hrdr-tui/src/app/activity_list.rs:162-165`,
`crates/hrdr-tui/src/app/transcript.rs:99-111`; `crates/hrdr-agent/src/pane.rs`
`transcript_evicted`/`take_transcript_evictions` (what the fix could hook).
