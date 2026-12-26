# Vim mode: no cursor when a line exactly fills the box

Raised 2026-12-26.

**Open:** in vim's Insert mode the cursor stands behind the last character. When
the line exactly fills the width of the box, that cell is outside it and no
cursor is drawn until the next letter wraps the line.

**What it takes:** in `VimEngine::render` (`crates/hrdr-editor/src/lib.rs`),
draw it at the start of a further row, or on the last cell; a test with a line
of exactly the text width.
