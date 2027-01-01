# TUI layout style: comfy and compact

2027-01-01

Owner request (2027-01-01), approved: keep the current look as the default
layout style, call it `comfy`, and add a `compact` style that removes the extra
vertical padding on transcript blocks so more text fits on screen at once.

**Where it fits:** the vertical padding decision — `render_block` /
`render_block_flush` (`crates/hrdr-tui/src/ui/block.rs`) and the `drop_bottom` /
`separate` decision in `crates/hrdr-tui/src/ui/assembly.rs` — is the single seam
both styles read.

**What it would take:**

- config key `[tui] layout = "comfy" | "compact"` (or the code's existing config
  shape), default `comfy`, and a `--layout` CLI flag;
- `comfy` stays exactly today's look (including a summary line's own bottom pad
  row); `compact` drops all blank pad rows between blocks and the separator row
  between two tinted blocks, while keeping the horizontal padding, the wrap
  width (wrapping stays identical), the tints and the left bars;
- with no pad rows, a summary line's hover rect hugs its text row — document
  that with the style;
- docs (`docs/tui.md`, `docs/tui-guide.md`, `docs/configuration.md`) and scroll
  / geometry tests parameterised over the style.

**Evidence:** `render_block` in `crates/hrdr-tui/src/ui/block.rs`, the chrome
decision in `crates/hrdr-tui/src/ui/assembly.rs`.
