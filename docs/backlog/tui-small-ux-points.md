# Small UX points in the TUI

Raised 2026-12-27, from a walk through the running program. Each is small and on
its own.

- **No provider yet:** the welcome text does not name `/login` or `/model`, and
  the first message retries for minutes without naming the address
  (`app/startup.rs`, the retry notices). One retry line that updates in place.
- **`Ctrl+C` throws a draft away:** put it on the `Ctrl+S` stash and say so
  (`app/keys.rs`; see [vim-mode-ux](vim-mode-ux.md)).
- **Trust page:** it says "any command you approve", but commands run without
  approval. Direct keys for the answers. Read `docs/security.md` first.
- **Markdown:** headings keep their `##`, a code block touches the text above
  it.
- **Sub-agent panes:** rows without type, time or step; nothing in the input box
  says whom you write to; no key to change panes; finished ones stay in the
  panel, though `docs/subagent-guide.md` says that they leave.
- **Background rows:** the cut marker is longer than what it saves and pushes
  the last log line away. Show the description, the time and the last line.
- **Pickers:** `/model` and `/effort` do not open on the current entry;
  `/model <text>` ignores the text; `/resume` shows sessions with the same name
  and nothing to tell them apart.
- **`/help`:** the keys come last and in no order; `Esc Esc`, `Ctrl+S`, `F3`,
  `Ctrl+]` and `!` are missing.
- **`/doctor`** splits its report between a page and a toast; **`/guardrails`**
  prints regular expressions before the reasons; **`/tools`** prints the whole
  text for the model; **`/find`** counts blocks, not hits; `history 1/8` stays
  after the box is cleared; `@s` ranks a `.pyc` file near `slug.py`.
- **Context gauge:** the unfilled part has text on `faint` (3.83:1 with
  tokyonight at truecolour; at 16 colours it is white on `DarkGray`).
