# Vim mode: the input cursor sits on the last column instead of wrapping

2027-01-01

The plain input cursor fix (2027-01-01) wrapped a cursor at the end of a full
visual row onto the next row's column 0 by giving that position a row of its own
in `compute_wrapped_layout` (`crates/hrdr-editor/src/lib.rs`) and removing
`PlainEngine::render`'s clamp. **Vim mode still has the old behaviour:**
`VimEngine::render` still clamps
`(visual(cur_col) - visual(start)).min(viewport.text_width - 1)`
(`crates/hrdr-editor/src/lib.rs`), so an Insert-mode cursor right after a row
that exactly fills the text width is drawn on that row's last cell.

**Open:** whether vim mode should match the plain engine. The clamped cell is
pinned by the existing test
`a_line_exactly_filling_the_text_width_keeps_the_cursor_visible`.

**What it would take:** the reviewer's note is that `VimEngine::render` already
computes `wrap_segments`/`visual`, so `dx` could be taken before the clamp and
placed at `(0, dy + 1)` with `desired_rows` grown for the virtual row — the same
shape the plain engine took — or the clamp stays and becomes a documented
vim-mode difference. `vim_mode` defaults to false
(`crates/hrdr-app/src/config.rs`), so the plain engine is the default input.

**Evidence:** `VimEngine::render` in `crates/hrdr-editor/src/lib.rs`,
`a_line_exactly_filling_the_text_width_keeps_the_cursor_visible`.
