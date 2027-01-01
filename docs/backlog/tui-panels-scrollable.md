# Live panels: what is left after the bounded window landed

2027-01-02. The todo, agent and background panels now draw a bounded page of
rows with a header naming the rest, and the wheel over a panel scrolls it
([tui.md](../tui.md#live-panels)). What is still open:

**Decisions waiting on the owner**

- **The todo panel's length fold now overlaps the window.**
  `todo_panel_max_items` (and the `▸ N more — click to show` row it drives)
  still truncates the active tasks, and that row is a click-to-reveal fold the
  window has made redundant — with a long list the fold row can sit below the
  first page. Retiring the config key is a user-visible removal (config, CLI
  flag, `HRDR_TODO_PANEL_MAX_ITEMS`, docs and the e2e tests around it), so it is
  the owner's call, not this slice's. The finished-tasks fold (`▸ N finished`)
  is a content fold, not a length one, and stays either way.
- **Screenshots.** A recapture of `docs/images/tui.png` / `sub-agents.png`
  (already open as [readme-screenshots-stale](readme-screenshots-stale.md))
  should show a panel longer than its page, so the header reads in the new
  capture too. Whether today's captures do is unverified here.
