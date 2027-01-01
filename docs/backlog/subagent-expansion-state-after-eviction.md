# A sub-agent pane's expansion state outlives its evicted entries

2027-01-02, raised by the perf-memory-bounds review.

**Open:** `open_entries` and `tool_groups[sub_pane]` are cleaned only on
collapse (`crates/hrdr-tui/src/app/activity_list.rs:162-165`), main-pane prune
(`crates/hrdr-tui/src/app/transcript.rs:99-111`), or session switch/clear. With
the new scrollback cap evicting sub-agent pane entries
(`crates/hrdr-agent/src/pane.rs`), a sub-agent pane's evicted `EntryId`s stay in
that state (and a released `PaneId` stays too, pre-existing). Bounded by how
many entries a user expanded, so small, but it grows forever over a long
session. Related: `pending_scroll_entry`/`pending_scroll_row`
(`crates/hrdr-tui/src/app.rs:546-551`) are index keyed, so a click-pin on a
sub-agent pane already past the cap can be consumed at an index shifted by a
replay in the same frame (`ui/mod.rs:153` `sync_panes` before `:469`
`pending_scroll_entry.take()`); the main pane clears the pin on prune
(`transcript.rs:167`), a sub-agent pane does not.

**What it would take:** prune `open_entries`/`tool_groups` for entries a pane
evicted (hook the pane eviction or diff ids after `sync_panes`), drop a released
pane's state, and re-anchor or clear index-keyed scroll pins when a pane evicts.

**Evidence:** `crates/hrdr-tui/src/app/activity_list.rs:162-165`,
`crates/hrdr-tui/src/app/transcript.rs:99-111`, `:167`,
`crates/hrdr-tui/src/app.rs:546-551`, `crates/hrdr-tui/src/ui/mod.rs:153`,
`:469`; perf-memory-bounds review (2027-01-02).
