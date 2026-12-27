# The TUI is unreadable on a light terminal

Raised 2026-12-27. Proposed to the owner, not confirmed yet.

**Open:** every built-in theme is dark and hrdr does not paint its background,
so on a white terminal a reply is pale blue on white, 1.61:1. `NO_COLOR` works
as a stopgap.

`muted` is measured against the theme's background, not the terminal's — hrdr
paints no page (see `docs/tui-guide.md`) — so on a light terminal the 4.5:1
promise holds only as far as the terminal's background is like the theme's. This
item decides that case.

**Options:** ship one light theme and choose it by the background that the
terminal reports; or paint the theme's background. The first keeps transparent
terminals as they are, but needs a query that some terminals never answer.

**Evidence:** seen in Alacritty with a white background, 2026-12-27.
