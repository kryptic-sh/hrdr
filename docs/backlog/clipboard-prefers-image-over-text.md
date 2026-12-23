# Clipboard: PNG wins over text and UI-thread calls

Raised 2026-10-18.

**Open:** two calls about the clipboard:

- `clipboard_paste` prefers `Png`, which `WindowsBackend::available` reports
  whenever `CF_DIBV5` is listed; Office puts a bitmap beside its text, so Ctrl+]
  on copied cells likely attaches a picture (unverified: no Office here). Prefer
  text over PNG when both exist (fixes Office cells, breaks a browser's "copy
  image"), or keep preferring the image?
- every clipboard call (`App::paste_clipboard`, `/paste`,
  `HrdrHost::read_clipboard`, `flush_clipboard` after every vim key) is a
  synchronous OS call on the UI thread, and `GetClipboardData` waits on a
  delayed-render source (Excel, Office). Moving writes to a worker still leaves
  hjkl's synchronous `Host::read_clipboard` waiting for it to drain — a design
  change, not a fix.

**What it takes:** owner choices on preference and whether to pursue an async
clipboard design.

**Options:** prefer text over PNG when both exist or keep preferring the image;
move clipboard calls off the UI thread or keep them synchronous on it.

**Recommendation (not an answer):** prefer text over PNG when both exist (fixes
Office cells), and keep clipboard calls on the UI thread — hjkl's
`Host::read_clipboard` is synchronous, so moving writes to a worker would still
make `"+p` wait for it to drain.

**Evidence:** `crates/hrdr-app/src/commands/helpers.rs` (`clipboard_paste`),
`crates/hrdr-tui/src/app/input.rs`, `crates/hrdr-editor/src/host.rs`,
`docs/tui.md#clipboard`.
