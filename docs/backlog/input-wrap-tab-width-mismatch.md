# The input wrap model and the cursor column disagree about tabs

2027-01-01

Found while reviewing the vim-mode cursor wrap fix (reviewer `#232`):
`cursor_segment_dx` in `crates/hrdr-editor/src/lib.rs` measures the cursor's
column with tab-stop expansion (`char_col_to_visual_col`), while `wrap_segments`
counts a `\t` as one cell (and the plain engine counts it as zero). On a
tab-bearing line — only reachable through paste, recall or `$EDITOR` — the
computed `dx` can reach `text_width` mid-row, so the wrapped-cursor rule puts a
normal-mode cursor on the row below and grows the input box where the old clamp
kept it on its row. Pre-existing mismatch in hjkl's wrap model, not a regression
of the cursor fix.

**What it would take:** decide the wrap model's tab width (one answer shared by
`wrap_segments`, `cursor_segment_dx` and the renderer), then compare the cursor
against the segment's painted end rather than `text_width`; pin it with an
editor test using a tab-bearing line in both engines.
