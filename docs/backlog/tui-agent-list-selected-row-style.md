# Selected agent row uses REVERSED, not the hover style or the whole line

2027-01-01

In the TUI agent list (`subagent_lines` in `crates/hrdr-tui/src/ui/panels.rs`)
the selected row is marked by adding `Modifier::REVERSED` to the row's span
style, so only the label's cells flip colours and the rest of the row keeps the
panel background. The pointer's hover highlight instead recolours each cell's
background across the whole clickable rect (`paint_hover` / `hover_colors` in
`crates/hrdr-tui/src/ui/mod.rs` and `crates/hrdr-tui/src/theme.rs`).

The owner wants the selected agent drawn in the hover style: the whole row's
background changes, not just the text.

## What it would take

- Style the selected row over the panel's full inner width with the hover
  background (the row is already a click target of known width).
- Keep the selection distinguishable when the pointer also hovers that row.
- Check contrast in both light and dark themes, and the 16-colour depth where
  hover is a no-op.
