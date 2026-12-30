# Sliding color-pulse animation on the active thinking/working spinner line

Raised 2026-12-30.

**Open:** the active thinking/working/running status line rendered beside the
braille spinner uses a static color.

**Owner spec (2026-12-30):** add a sliding color-pulse / shimmer animation
across the text on the active spinner line (similar to CLI animations in agy,
Codex, and Claude Code), respecting `NO_COLOR` and reduced color-depth / ASCII
settings.

**What it takes:** tick-driven per-character color sweep on the active spinner
status line in `crates/hrdr-tui/src/ui/` with clean fallback under `NO_COLOR` /
16-color modes, plus unit tests.

**Evidence:** `crates/hrdr-tui/src/ui/status.rs` and
`crates/hrdr-tui/src/ui/tool_group.rs`.
