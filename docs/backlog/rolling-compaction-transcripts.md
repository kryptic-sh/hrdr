# Session transcripts grow forever across compactions

2027-01-01.

**Open:** a session's `<id>.jsonl` transcript is one append-only file for the
session's whole life; compaction summarizes messages but does not roll the
transcript, so the active file keeps growing. The owner wants a rolling layout:
after every compaction the new transcript continues in a fresh file while the
previous transcript stays on disk; on the next compaction the oldest transcript
file is compressed, keeping the active `.jsonl` manageable.

**What it takes:** decide and implement segment naming/order (e.g. active
`<id>.jsonl` plus numbered previous segments, compressed with the existing zstd
support), rotation on compaction, compressing the oldest segment when a newer
compaction rolls again, and ordered reading/folding across segments for resume,
TUI transcript/backfill/find/export, hub history and retention/purge. Coordinate
with the transcript-core storage seam (Slice 2, which owns the durable session
layout and golden fixtures) so the format is decided there rather than bolted
on. Tests for rotation, compression trigger, ordered resume/backfill, torn lines
and retention; docs and changelog.

**Evidence:** session transcript path/layout and `TranscriptLog` in
`crates/hrdr-agent/src/session/mod.rs` and `transcript_log.rs`; compaction
writes summaries but leaves the transcript file; `docs/compaction.md` and
`docs/sessions.md` own the topic.
