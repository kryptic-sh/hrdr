# Hub repeats the usage line in the transcript instead of showing it once

2027-01-02, from the owner using the hub. The hub's transcript shows the line

`in: 146739 · out: 63 · turn: $0.0006 · session: $22.0216`

several times in one session. `crates/hrdr-agent/web/hub/src/App.svelte` folds
every `usage` stream event into its own transcript item
(`addItem({ type: "usage", text: ... })`), so the line repeats once per model
round.

The TUI shows usage once, in the bottom status row
(`crates/hrdr-tui/src/ui/status.rs`), not as a transcript entry per round.

## What is open

Show usage in the hub once, outside the transcript and kept current — a status
strip at the bottom of the session view like the TUI's, or at least one usage
row pinned at the end — instead of an item appended per round. Decide whether
the per-turn values belong there at all or only the session totals.

## What it takes

Move the `usage` event out of the transcript item list in the PWA (`App.svelte`,
`src/lib/transcript-items.js`, `TranscriptItem.svelte`'s `usage-pill`) into
session state rendered once; tests for a two-round stream showing a single usage
readout; `docs/hub.md` updated; `dist/` rebuilt.
