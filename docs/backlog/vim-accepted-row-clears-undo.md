# Vim mode: accepting a completion row clears the undo history

Raised 2026-12-26.

**Open:** `apply_completion` (`crates/hrdr-tui/src/app/completion.rs`) puts the
row in with `set_content`, which starts a fresh undo history. After `Tab` or
`Enter` in the popup, `u` brings nothing back of what was typed before.

**What it takes:** probably `replace_content` there, which is one undoable edit;
a test that accepts a row and presses `Esc`, `u`.
