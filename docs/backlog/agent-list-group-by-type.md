# Group the agent list by type

2027-01-01

Owner request (2027-01-01, this batch): the agent list should be grouped by
agent type — the main agent at the top, then one contiguous group per type
(`PaneRow.kind`: the profile name, else `subagent`).

## Decision (owner, 2027-01-01)

- **Group order: first appearance.** Each type's group sits in the list at the
  spawn order of its oldest agent; a type not seen before is appended below the
  existing groups. Once a group exists it never moves, so the click-target rows
  stay put when an agent starts or finishes — the list is a column of click
  targets (`agent_row_line` cut to the panel's columns; a click on row N means
  agent N), which is why running-group-first or newest-first were declined. Main
  is pinned first, as today.
- **Within a group:** keep today's rule — running/idle before Done, stable by
  spawn order.
- **No group header rows:** every row already prints its type (`kind · title`),
  so contiguity carries the grouping without spending a non-clickable row.

## What it would take

- `subagent_lines` / `agent_sort_key` in `crates/hrdr-tui/src/ui/panels.rs`:
  sort by (group rank, status key, spawn order), the rank being the first index
  of that `kind` among the sub-agent rows as `pane_rows`
  (`crates/hrdr-app/src/pane.rs`) returns them. Keep the Done fold and the
  `SUBAGENT_PANEL_MAX_ROWS` / `subagent_scroll` window counting rows after
  grouping.
- Tests in `crates/hrdr-tui/src/ui/` for: groups in first-appearance order
  (including a group whose first agent has finished staying in place, and a new
  type appended when its first agent spawns), within-group ordering, and the
  scroll window still dropping the oldest rows.
- Docs: `docs/tui-guide.md` (agent list behaviour) and `docs/tui.md`.

## Evidence

`agent_sort_key` and `subagent_lines` in `crates/hrdr-tui/src/ui/panels.rs`;
`pane_rows` / `pane_row_kind` in `crates/hrdr-app/src/pane.rs`;
`agent_row_title` for the row's `kind · title` layout.
