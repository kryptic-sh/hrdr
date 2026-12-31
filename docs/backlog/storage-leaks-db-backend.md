# Storage leaks for a future database backend

Raised 2026-12-20.

**Open:** `AgentRegistry` holds a concrete
`TranscriptWriter = Arc<Mutex<TranscriptLog>>` attached by path;
`BackfillSpec { path, end_offset }` / `read_transcript_prefix` /
`TailTranscriptLoad.prefix_end_offset` are JSONL byte offsets read by the TUI
itself; `read_transcript_tail` budgets by turns where the hub needs size; the
layout has one owner in `session/store.rs` (`SessionStore`, which
`Session::fork_in` takes for the copy's own paths), but `load_path_tail_first`'s
`load_path_inner` and `Session::fork_in` still build the sibling `<id>.jsonl`
path themselves; `TranscriptLog::create`, `PersistedSubagentRun::load`,
`delegation/restore.rs`, `session/retention.rs` and `session_host/persist.rs`
join `<id>.jsonl` by hand; and `resolve_transcript_path` /
`inspect_transcript_retention` resolve a path they are handed;
`PersistedSubagentRun` keys runs by `transcript_dir: SessionRelativePath` plus
stem; four parallel event stores remain (`AgentEntry.events`, the `.jsonl`, the
hub client replay, the hub server ring).

**What it takes:** one transcript store boundary (reader/writer/history/backfill
by size), canonical ids, merge the four event stores;
[transcript-core](../plan/transcript-core.md) Slice 2; audit facts in
`docs/transcript-core.md#behaviour-inventory`.
