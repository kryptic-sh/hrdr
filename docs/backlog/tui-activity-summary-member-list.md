# Activity summary expands to a full fan-out instead of a member list

2027-01-01

An activity section (consecutive thinking blocks and groupable tool calls)
collapses behind one summary line, and clicking it expands **every** member in
full (`tool_groups` in `crates/hrdr-tui/src/app.rs`, `assemble_transcript` in
`crates/hrdr-tui/src/ui/assembly.rs`). On a long section that dumps hundreds of
lines into the transcript and loses the reader's place.

Owner request (2027-01-01): the summary line should expand to a **list of
one-line summaries — one per thinking block and tool call**. Clicking an
individual line expands that member only. Clicking the blank lines between them
closes the list again.

## What it would take

- Third state for a section: collapsed → **listed** → member body open.
  `tool_groups` open means listed; `open_entries` means a member's body is open
  (several at once allowed). Clicking a member line toggles that member only;
  clicking the section summary toggles listed ↔ collapsed and keeps the current
  pin-the-summary-row scroll behaviour.
- Each list line reuses the existing one-line renderers: thinking →
  `▸ thinking — <first line, truncated>`; a tool → its one-line summary
  (`shell: cargo test -p x`, `edit src/foo.rs (+12 −3)`) with status glyph
  (running / ✓ / ✗), duration, and errors visually distinct. Indent + `▸`/`▾`
  caret for membership.
- Click handling: list rows are their own `ChunkTarget` variant (so keyboard can
  reuse them). Closing by blank lines only applies to the separator rows
  **between** list lines, never to blank rows inside an open member body.
- Keyboard parity in the same design: Up/Down (or `j`/`k`) across the list rows,
  Enter/Space toggles a member, the summary row (or `Esc`) toggles the list.
- Pairs with the queued section background
  (`tui-expanded-summary-background.md`): the list sits on the section's own
  background.
- `/verbose` and `/thinking on` keep showing everything fully; state stays
  transient (not persisted), as `tool_groups`/`open_entries` are today.
- The hub's "activity summary lines" item wants the same three states, so define
  the model once in the shared transcript core rather than twice.
- Tests: list shows one row per member; clicking a row opens only that member;
  clicking the summary folds the list; separator clicks close, member-body blank
  rows do not; keyboard navigation and toggle; scroll pin holds the row under
  the pointer.
