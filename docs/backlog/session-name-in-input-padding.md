# Show the session name on the right of the input box

2027-01-01

Owner request (2027-01-01): put the session name on the **top right** of the
input box, mirroring the bits that already sit on the top left.

`draw_input` (`crates/hrdr-tui/src/ui/mod.rs`) uses the input pane's top padding
row as a status line: attachments, stashed drafts and history position are
joined with `·` and drawn from the left. Nothing is drawn on the right.

**Open:** what to show and when — the session name right-aligned on that same
row: both sides share the one row (clip or truncate when the pane is narrow, the
name alone when there are no bits, nothing when the session is unnamed). The
banner row above and the `statusline_padded` geometry stay as they are.

**Would take:** the right-aligned draw on the padding row, tests beside the
existing input padding tests in `crates/hrdr-tui/src/ui/`, and the TUI docs
(`docs/tui.md`, `docs/tui-guide.md`).
