# Vim mode: Enter scrolls the first line out of the box

Raised 2026-12-26.

**Open:** in vim's Insert mode the input box grows by a row for a new line, but
is scrolled as if it had not. After `a`, `Enter`, `b`, `Enter` it shows line 2,
line 3 and a `~`, and line 1 is back only with the next letter. After two
`Enter`s in a row it stays away for longer. Seen in the real program, frame by
frame. Text that is put in at once (a recall, `$EDITOR`) is drawn from its first
line, while it fits the box.

**Cause:** hjkl scrolls at the end of each key, by the height of the last frame;
`VimEngine::render` then publishes the new height, but the scroll stays until
the next key.

**What it takes:** in `VimEngine::render` or `desired_rows`
(`crates/hrdr-editor/src/lib.rs`), scroll back while the box has free rows below
the text, and keep the cursor in view where the box is at its limit; a test that
types lines and draws a frame after each key.
