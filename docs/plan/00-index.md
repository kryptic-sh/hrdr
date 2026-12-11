# Plans

The list of phases. One line per phase: a link to its file and its status. Each
phase file says what is intended, in what order, and what is still open; the
[backlog](../backlog.md) holds what was raised and not done.

- [01 — One messaging seam](01-messaging-seam.md) — in progress (investigation)
- [03 — Peer messaging across machines](03-remote-messaging.md) — discussion;
  starts after 01 lands
- [04 — Background shell panel](04-background-panel.md) — in progress — slices 1
  and 2 shipped; presentation (keyboard selection, live popup, view scope) open
- [05 — Custom status line, usage and hudr](05-statusline-usage.md) — in
  progress — the custom command shipped 2026-12-12; the in-process hudr bar is
  the default and is being wired against hudr 0.4.1
- [06 — Sub-agent lifecycle](06-subagent-lifecycle.md) — planned (priority,
  requested 2026-12-12): persist every run, restore it as a row, retain a
  finished agent so work can be sent back, then headless parity
