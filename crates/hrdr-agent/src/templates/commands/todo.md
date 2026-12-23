---
name: todo
description: report what is left to work on from the session context
---

Review the current session context — everything we've discussed, decided, and
changed in this session — and report what remains to be done.

1. Scan the conversation and tool outputs for unfinished items: tasks we said
   we'd do but haven't, decisions deferred, loose ends, follow-ups mentioned.
2. Also check the working tree: uncommitted changes, TODO comments in code,
   half-finished refactors, scratch files.
3. Report a concise list grouped by:
   - **Immediate** — items we are mid-way through and should finish now.
   - **Next** — items queued after the current one.
   - **Later** — deferred or nice-to-have items.
4. Each entry: one sentence describing the item and its current state. No
   speculation, no filler — only what the context actually says.
5. If nothing is left, say so plainly.
6. Route the list by where you're working:
   - **Inside a git repo** → in the project's own backlog layout: its
     `AGENTS.md` or docs index, else what exists, as found and never converted
     (`docs/backlog/README.md`, `docs/backlog.md`, or a root `backlog.md`); with
     none, one `docs/backlog/<kebab-name>.md` per item and its line, under its
     area, in `docs/backlog/README.md`. Add every item that is not already
     there, following the layout's conventions (symbol names, not line numbers;
     delete an entry once done).
   - **Not inside a git repo** (working on something git doesn't track) → do NOT
     write to disk.
