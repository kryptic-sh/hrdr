# The main session's tail-first resume never skips anything

Raised 2026-12-20.

**Open:** `read_transcript_tail` counts `Record::Start` lines to find the newest
turns, but only `delegation/worker.rs` writes one; the main session's jsonl has
none, so `prefix_end_offset` is always 0 and `Session::load_path_tail_first`
folds the whole file. Once tail-first resume skips a prefix, `last_cost_before`
will read that prefix backward on every resume whose tail has no `cost` line.
Found by reading only.

**What it takes:** give the main jsonl a turn boundary `read_transcript_tail`
can count (for example treat its `Steered` lines or write a `Start` per main
turn) so tail-first resume actually skips; keep `last_cost_before` bounded once
it does.

**Evidence:** `crates/hrdr-agent/src/transcript_log.rs` (`read_transcript_tail`,
`is_start_record_line`, `last_cost_before`), `delegation/worker.rs`
(`Record::Start`), `Session::load_path_tail_first`; diagnosis also in
`docs/sessions.md#on-disk-layout`.
