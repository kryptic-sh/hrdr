# No clickable excerpt of the last user message while scrolled up

2027-01-01

The owner wants a sticky excerpt at the top of the transcript area while the
view is scrolled away from the bottom, showing the last user message above the
viewport and jumping to it when clicked.

Intended behaviour:

- Scrolled to the bottom: no excerpt (the last user message is the one being
  answered).
- Scroll up past the last user message: the excerpt appears at the top of the
  transcript area.
- Click it: the transcript scrolls to that message (the existing `pending_goto`
  / `pending_scroll_entry` jump path in `crates/hrdr-tui/src/ui/mod.rs`); once
  that message is in the viewport, the excerpt now names the last user message
  above it, and so on.

## What it would take

- Find the newest user entry ending above the viewport's first visible row from
  the assembled transcript (`crates/hrdr-tui/src/ui/assembly.rs`, which already
  maps 1-based user/assistant messages to chunks for `/goto`).
- Draw the excerpt as a one-row band at the top of the transcript area, clipped
  to its width, as a click target that reuses the goto jump; keep the viewport
  height accounting straight (it must not shift the rows under it).
- Works with wrapped transcripts, a status line wrapped over several rows, and
  the queued-message panel; hide it when the newest user message is the last one
  in the transcript and already visible.
- Tests in `crates/hrdr-tui/src/ui/` for which message the excerpt names at a
  given scroll offset and that clicking it scrolls that message into view.
