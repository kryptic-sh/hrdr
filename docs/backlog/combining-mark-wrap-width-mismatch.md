# A combining mark counts one cell in the vim wrap model and zero in its cursor math

2027-01-01

Found while fixing the input's tab width (reviewer `#287`): in hjkl 0.47.0 a
zero-width combining mark counts one cell in `wrap_segments`
(`hjkl-buffer/src/wrap.rs`, `c.width().unwrap_or(1).max(1)`) and zero in
`geom::cell_width` (`ch.width().unwrap_or(1)`, where `Some(0)` stays `0`).
`char_width` in `crates/hrdr-editor/src/lib.rs` also gives zero, so the plain
engine is self-consistent (its layout and its ratatui paint both fold the mark
into the base glyph) while the vim engine is not: per mark in a wrapped segment
the row wraps one cell early and `cursor_segment_cell` lands the cursor one cell
right of its glyph.

**Open:** decide which width the vim path wants — one cell (matching
`wrap_segments`) or zero (matching `cell_width` and the plain engine) — and make
`Viewport`/`char_col_to_visual_col` agree with it, or accept hjkl's split and
keep the cursor off wrapped combining marks. Reachable the same way a tab is:
paste, recall or `$EDITOR`.

**What it would take:** the same shape as the tab fix — one width value both the
wrap and the cursor math read, then a test per engine with a `e` + combining
mark line (mid-row, at the right edge, cursor on the mark) that fails on the old
behaviour.

**Evidence:** `hjkl_buffer::wrap::wrap_segments` vs
`hjkl_buffer::geom::cell_width` in `hjkl-buffer-0.47.0`, `char_width` and
`cursor_segment_cell` in `crates/hrdr-editor/src/lib.rs`.
