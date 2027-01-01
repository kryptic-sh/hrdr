# The input cursor sits on the last column instead of wrapping to the next row

2027-01-01

Owner bug report (2027-01-01, long-standing): with the cursor at the end of the
input box's text, the cursor block is drawn on the last column of a full wrapped
row (over the last character, "before the i") instead of at column 0 of the next
row. Typing one more letter so the line breaks puts it right again on the row
below.

**Cause (from the code):** the plain editor wraps text with
`compute_wrapped_layout` (`crates/hrdr-editor/src/lib.rs`) and draws the cursor
at `layout.cursor_pos(cursor)` clamped into the box in `PlainEngine::render`
(`crates/hrdr-editor/src/plain.rs`):
`sx = (ccol as u16).min(area.width.saturating_sub(1))`. When the cursor's column
is the full row width — the position right after a row that fills the box
exactly, including `positions[n]` for text ending on such a row — the clamp
keeps the cursor on the last cell of that row, on top of its last character,
rather than the soft-wrap position `(row + 1, 0)`. Once a character wraps to a
new row the position is a normal `(row, col)` and looks right.

**What it would take:** make a cursor at the end of a full visual row render at
column 0 of a following row (a virtual row, as editors do — scroll the box so
that row is visible when the box height is capped), in the plain engine; check
whether the vim engine's renderer shares the same clamp. Tests in
`crates/hrdr-editor` (layout/cursor position for text whose line exactly fills
the width, and the rendered cursor cell from `TestBackend::get_cursor_position`)
plus a TUI-level check if the clamp is repeated there.

**Evidence:** `compute_wrapped_layout` / `WrappedLayout::cursor_pos`
(`crates/hrdr-editor/src/lib.rs`), `PlainEngine::render`
(`crates/hrdr-editor/src/plain.rs`).
