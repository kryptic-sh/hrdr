# Expanded described shell click toggles preview instead of summary, and summary/child share tool_idx

Raised 2026-12-30.

**Open:** two related click/scroll defects on expanded tool groups:

- Clicking a described `shell` command inside an expanded `ran 1 command` group
  hits the `described_shell` branch in `toggle_tool_at`
  (`crates/hrdr-tui/src/app/mouse.rs`) and toggles its raw command preview
  (`detail_open`) instead of collapsing the summary, unlike every other grouped
  tool call.
- Both the summary block and the first child tool call carry
  `tool_idx: Some(head)` (`crates/hrdr-tui/src/ui/tool_group.rs`). When the
  summary scrolls above the viewport, `tool_hits` resolves `head` to the child
  rect (flipping click behavior and pinning the collapsed header to the child's
  row), and `entry_pin` (`crates/hrdr-tui/src/ui/mod.rs`) resolves
  `tool_idx == Some(head)` to the summary instead of the clicked child, jumping
  the viewport.

**What it takes:** give summary and child chunks distinct hit/pin identities and
align described-shell click behavior with the one-expansion-level group model
(with tests covering scrolled-off summary and click-pinning).

**Evidence:** `toggle_tool_at` (`crates/hrdr-tui/src/app/mouse.rs`),
`tool_call_block` (`crates/hrdr-tui/src/ui/tool_group.rs`), `entry_pin` and
`tool_hits` (`crates/hrdr-tui/src/ui/mod.rs`).
