# Clipboard: text wins over a picture

Raised 2026-10-18.

**Open:** `clipboard_paste` prefers `Png`, which `WindowsBackend::available`
reports whenever `CF_DIBV5` is listed; Office puts a bitmap beside its text, so
Ctrl+] on copied cells likely attaches a picture (unverified: no Office here).

**Decided (owner, 2026-12-26):** prefer text over PNG when both exist. This
fixes Office cells; a browser's "copy image" that also offers text then pastes
the text. Clipboard calls stay on the UI thread, since hjkl's
`Host::read_clipboard` is synchronous and would still wait for a worker to
drain.

**What it takes:** the order in `clipboard_paste`, a test with both formats
present, `docs/tui.md#clipboard` and the changelog.

**Evidence:** `crates/hrdr-app/src/commands/helpers.rs` (`clipboard_paste`),
`crates/hrdr-tui/src/app/input.rs`, `crates/hrdr-editor/src/host.rs`,
`docs/tui.md#clipboard`.
