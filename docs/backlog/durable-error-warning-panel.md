# Durable session-scoped error/warning panel (`F2` + `/errors`)

Raised 2026-12-18 (design decided; recorded in
`docs/sessions.md#what-a-session-persists`).

**Open:** build the durable panel: a model plus derive of failed-tool entries
from the transcript (and fix the stale `EntryKind::Notice` doc comment in
`transcript.rs`); structured source capture at the listed sources, bounded
persistence (newest 500 records or 30 days, 4 KiB detail cap) and dedupe; the
`F2` + `/errors` panel, jump to anchored message, unread badge with `d`,
error/warning filters; headless `hrdr run` writes NDJSON to stderr;
`docs/tui-guide.md` and e2e. `ErrorLog` is taken by the `tracing` ring, so the
model needs another name. The existing `/errors` renders only the process-wide
tracing ring, not this panel.

**What it takes:** four slices: (1) the model plus a derive of failed-tool
entries from the transcript, and tests; (2) structured capture, bounded
persistence and dedupe; (3) the `F2` + `/errors` panel, jump and unread count;
(4) `docs/tui-guide.md` and e2e. The dedupe anchor is the transcript message
index, because `EntryId` and pane ids are process-local.
