# Clickable-target hover as a background change, with clickable scrollbar

Raised 2026-12-18.

**Open:** `draw_hover` → `paint_hover` (`crates/hrdr-tui/src/ui/mod.rs`) adds
`Modifier::UNDERLINED` to every cell in the hit rect; it should change each
cell's background slightly — 10% darker when the colour is light, 10% lighter
when dark, no underline. Hover must apply only to elements with a click/expand
action: verbose-mode collapsible sections already expanded must not be hover
targets; file-change (`edit`/`replace`) panels are not collapsible/expandable
and must not be hover targets. The scrollbar should be clickable: clicking a
position scrolls the transcript to that position. Update tests asserting
underlining in `app/e2e/mouse.rs` and `app/e2e/ask.rs` to assert the background
change; add scrollbar-click and non-hoverable panel tests.

**What it takes:** UI changes plus tests listed; not implemented.
