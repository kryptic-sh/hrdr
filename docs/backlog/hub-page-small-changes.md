# Small changes to the hub page

Raised 2026-12-27. Approved by the owner the same day. The page is in
`crates/hrdr-agent/web/hub/src`.

- **Sessions that wait for you come first,** one of them opens by default, and
  their number stands on the Sessions button and in the tab's title
  (`planSelection`, `groupSessions`).
- **One line per tool call,** opened by a tap: a path or a description instead
  of raw JSON, shell output once and not twice, a failure with its last lines,
  an edit with a coloured diff (`TranscriptItem.svelte`; see
  [thinking-tool-grouping](thinking-tool-grouping.md)).
- **A "new messages" button** while scrolled up; sending jumps to the bottom.
- **Clearer question cards:** full-width buttons, no green on "Chat about this".
- **Stop while a question is open** (`cancelVisible`), and a way to dismiss it.
- **A note under a slash command** that its output is not shown here
  ([hub-remote-slash-and-shell-output](hub-remote-slash-and-shell-output.md)).
- **The same text typed again while the first is being sent** is cleared with it
  (`sendPrompt` compares texts, not edits). Rare; fix it when the box is next
  worked on.
