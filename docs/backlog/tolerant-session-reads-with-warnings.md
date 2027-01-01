# A session or run snapshot fails as a whole on one unreadable record

2027-01-01

Owner direction: reading a session or transcript file should **warn and load
what it can**, never fail the whole file because of one unreadable field,
variant or record — that is what makes a format change a rebirth crash.

Today the `.jsonl` event trail already tolerates a bad line
(`transcript_log::read_transcript` skips what does not decode), but the `.json`
snapshot is one strict `serde` graph: `Session::parse_path` fails on the first
bad value (`SessionRelativePath` refusing an absolute run path crashed every
rebirth), and an unknown enum variant fails a whole run snapshot — a variant
from a newer build, or a bare `"origin":"Summary"` written before
`MessageOrigin::Summary` gained its payload (see
`crates/hrdr-llm/src/types.rs`).

## What it would take

- Collect read problems instead of stopping at the first: a warning list on the
  loaded `Session` (what was dropped, what fallback was used, where), reported
  the way `attachment_losses` already is, and shown to the user on resume (see
  `docs/backlog/durable-error-warning-panel.md`).
- Tolerant reads for the snapshot graph: an unknown enum variant warns and takes
  a safe fallback or drops the record; an unusable run path warns and leaves the
  run without a transcript dir; a message or entry that does not decode is
  skipped while the rest of the conversation loads.
- Hard errors only where nothing can be loaded: not JSON at all, the size cap, a
  file that cannot be read.
- The security bound does not bend to tolerance: a value that would resolve
  outside its session is warned about and dropped, never accepted.
- Tests: a session file with one bad message, one unknown origin variant and one
  unusable run path loads its valid content and reports each warning; a run
  snapshot with one bad message still shows the rest of its history.
