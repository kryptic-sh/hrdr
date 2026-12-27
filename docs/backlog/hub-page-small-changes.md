# Small changes to the hub page

Raised 2026-12-27. Approved by the owner the same day. The page is in
`crates/hrdr-agent/web/hub/src`.

- **One line per tool call,** opened by a tap: a path or a description instead
  of raw JSON, shell output once and not twice, a failure with its last lines,
  an edit with a coloured diff (`TranscriptItem.svelte`; see
  [thinking-tool-grouping](thinking-tool-grouping.md)).
- **Clearer question cards:** full-width buttons, no green on "Chat about this".
- **Stop while a question is open** (`cancelVisible`), and a way to dismiss it.
- **The same text typed again while the first is being sent** is cleared with it
  (`sendPrompt` compares texts, not edits). Rare; fix it when the box is next
  worked on.
