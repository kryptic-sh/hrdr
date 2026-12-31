# Storage leaks for a future database backend

Raised 2026-12-20.

**Open:** `AgentRegistry` holds a concrete
`TranscriptWriter = Arc<Mutex<TranscriptLog>>` attached by path;
`BackfillSpec { path, end_offset }` / `read_transcript_prefix` /
`TailTranscriptLoad.prefix_end_offset` are JSONL byte offsets read by the TUI
itself; `read_transcript_tail` budgets by turns where the hub needs size; the
layout has one home in `session/store.rs` (`SessionStore`, taken by
`Session::fork_in`), but `load_path_tail_first` still builds the sibling
`<id>.jsonl` path itself and `resolve_transcript_path` /
`inspect_transcript_retention` resolve a path they are handed;
`PersistedSubagentRun` keys runs by `transcript_dir: PathBuf` plus stem; four
parallel event stores remain (`AgentEntry.events`, the `.jsonl`, the hub client
replay, the hub server ring).

**What it takes:** one transcript store boundary (reader/writer/history/backfill
by size), canonical ids, merge the four event stores;
[transcript-core](../plan/transcript-core.md) Slice 2; audit facts in
`docs/transcript-core.md#behaviour-inventory`.
