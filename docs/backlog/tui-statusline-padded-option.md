# Status line has no snug (unpadded) rendering option

2027-01-01

The built-in status line is always drawn in its current padded style: there is a
gap between it and the input box, and a gap below it. The owner wants an option
for a snug style — like other harnesses — that sits flush against the input box
with no gap above or below it, while keeping the same left and right padding the
transcript rows use.

## What it would take

- A config key `statusline_padded` (the `statusline_*` family, boolean states
  the positive, CLI `--statusline-padded` / `--no-statusline-padded`), default
  `false` — padded stays reachable, snug is the default.
- The status bar's layout in `crates/hrdr-tui/src/ui/mod.rs` and
  `crates/hrdr-tui/src/ui/status.rs` draws the gaps around it (`draw_statusbar`
  / the status-bar area height); the unpadded style removes only those gaps and
  keeps the usual left/right padding.
- The custom status command's spans (`custom_status_spans`) and the wrapped rows
  keep their alignment in both styles, and the terminal still
  restores/re-renders cleanly when the option flips in config reload.
- Check against a multi-row wrapped status line and a small terminal.
