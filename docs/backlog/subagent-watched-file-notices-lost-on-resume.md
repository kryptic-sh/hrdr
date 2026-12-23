# A sub-agent pane's watched-file notices and diffs are lost on resume

Raised 2026-12-21.

**Open:** `App::emit_watched_file_changes` appends a sub-agent's
`WatchedFileChange` (notice and diff) straight to its pane with
`Pane::append_transcript`, but a sub-agent's saved record is its event log
(`AgentRegistry::record`, written through `transcript_log.rs`), so those entries
are not in it and a resumed session does not show them.

**What it takes:** record the notice as `AgentEvent::Notice`; the diff needs a
new `AgentEvent` variant plus a `transcript_log.rs` record type.
