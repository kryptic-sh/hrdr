# Move to hudr 0.8.0 and its new layouts

2026-12-26.

**Open:** hrdr pins hudr 0.5. hudr 0.7.0 is out with a split layout (left and
right sides), `preset`, multi-line `[[layout.lines]]` and a sibling
`layout.toml`. hudr 0.8.0, out since 2026-12-27, holds every breaking library
change in one release: `HudState::branch` becomes `git`, `ctx_used` and
`ctx_window` get a `_tokens` suffix, the three `subagents_*` fields become
`subagents: Option<SubagentCounts>`, `style_cfg` becomes `common`,
`ColorSpec::Hex` becomes `Text`, and the config keys `padding`, `fallback_width`
and `max_width` become `*_cols`.

**Decided (owner, 2026-12-26):** straight to 0.8.0 once it is out. Multi-line
layouts need hrdr's status row to grow ([hudr-status-row](hudr-status-row.md)).

**What it takes:** update the dependency, the input mapping and rendering in
`crates/hrdr-tui/src/hudr_status.rs`, the `[hudr]` pass-through in
`crates/hrdr-agent/src/config/tables.rs`, the payload in
`crates/hrdr-app/src/statusline.rs`, their tests, and the status-line user docs.
hudr 0.8.0 also has what hrdr asked for; use it to remove hrdr's workarounds:
`render::render_lines` (styled runs, so no ANSI parsing here; the number of
lines gives the row height), `RawSubagents::Counts` on the input,
`Config::load_best_effort` (one message per faulty file), `Config::source_paths`
for the reload check, and `Config::limit_to_ascii`, called last.
`Config::load_from` returns the `Config` alone. Flat payload keys were declined,
so the nested `cost`, `vim` and `subagents` shapes stay.

**Possible today, on hudr 0.5:** `HudInput` already takes `ttft` (seconds) and
`branch`, used when hudr finds no git branch itself. hrdr's payload has both and
`input` in `hudr_status.rs` does not pass them on; its doc comment then changes
too.
