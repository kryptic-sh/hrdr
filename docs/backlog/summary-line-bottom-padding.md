# A summary line's hover highlight has no bottom pad row

2027-01-01

Owner UX report (2027-01-01): hovering a transcript summary line looks wrong —
the highlight covers the block's top pad row and its text, but nothing below it,
so the box is lopsided.

**Cause (from the code):** `render_block` (`crates/hrdr-tui/src/ui/block.rs`)
gives every block one blank pad row above and below, but `assembly.rs` drops a
`Color::Reset` block's bottom pad when the next block is also `Color::Reset`
(`let drop_bottom = untinted && next_untinted == Some(true);`) — the next
block's top pad is the gap. A summary line followed by the model's text is
exactly that pair, so the summary's own row span (and therefore the hover
`HitRect` built from it in `crates/hrdr-tui/src/ui/mod.rs`) has no bottom pad
row.

**What the owner asked for:** summary lines carry their own bottom pad row as
well as the top, and the model's text output blocks lose their padding — the
rendered layout stays the same (one blank row between the summary and the text),
only the hover highlight becomes symmetric. Model output blocks stay on the page
background (no tint, no left bar) — owner decision, 2027-01-01.

**Evidence:** `render_block` / `render_block_flush` in
`crates/hrdr-tui/src/ui/block.rs`, the `drop_bottom`/`separate` decision in
`crates/hrdr-tui/src/ui/assembly.rs`, the per-chunk hover rect in
`crates/hrdr-tui/src/ui/mod.rs`, `activity_summary_block`
(`crates/hrdr-tui/src/ui/tool_group.rs`) and `thinking_summary_lines`.
