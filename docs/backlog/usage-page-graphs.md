# The `/usage` page shows no graphs

2027-01-01

Owner request (2027-01-01): the `/usage` command page render should show graphs
where the numbers suit them — the page is built as text by `render_usage_page`
(`crates/hrdr-agent/src/usage_report.rs`) and printed into the transcript
(`crates/hrdr-tui/src/app/commands/usage_view.rs`), so any chart is either drawn
from text glyphs or a rendered panel.

**Open:** which figures get drawn and by what means — a quota or context share
is a bar, usage over days is a sparkline, a session's per-turn cost a small
table. Decide first whether the graphs are Unicode text (block glyphs, braille,
sparkline characters — no extra width budget, works in the transcript) or a
dedicated panel/TUI widget, and which of the page's sections earn one (quota
pools, provider balances, session totals, per-model spend).

**What it would take:** a chart helper beside the page builder, the sections
that use it, keep the plain-text fallback readable at narrow widths and for
copy-paste, tests for the drawn rows (width, empty data, a single value, a very
large value), and the docs (`docs/tui.md` and the usage page notes).

**Evidence:** `render_usage_page` in `crates/hrdr-agent/src/usage_report.rs`,
`usage_view.rs` in `crates/hrdr-tui/src/app/commands/`.
