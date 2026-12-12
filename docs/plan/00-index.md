# Plans

The list of phases. One line per phase: a link to its file and its status. Each
phase file says what is intended, in what order, and what is still open; the
[backlog](../backlog.md) holds what was raised and not done.

- [01 — One messaging seam](01-messaging-seam.md) — in progress (investigation)
- [03 — Peer messaging across machines](03-remote-messaging.md) — discussion;
  starts after 01 lands
- [04 — Background shell panel](04-background-panel.md) — in progress — slices 1
  and 2 shipped; presentation (keyboard selection, live popup, view scope) open
- [05 — Custom status line, usage and hudr](05-statusline-usage.md) — shipped
  2026-12-12 — the custom command, and hudr's in-process bar as the default
  status row with `native` as the opt-out
- [06 — Sub-agent lifecycle](06-subagent-lifecycle.md) — in progress (priority,
  requested 2026-12-12) — slices 1 and 2 shipped: every run is persisted and
  restored as a view-only row, and a finished live run stays steerable for its
  retention window; rebuilding a restored run into a live agent, and headless
  parity, are open
- [07 — ASCII mode for the whole TUI](07-ascii-mode.md) — in progress (requested
  2026-12-12) — slices 1 and 2 shipped: the `glyph_mode` / `color` knobs and
  their detection, then the buffer glyph pass, the colour-depth mapping and the
  `icons`/hudr integration; slice 3 (the pty colour pin, the startup-notice typo
  and the trust-prompt pass) is open
