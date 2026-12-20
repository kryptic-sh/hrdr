# 05 — Custom status line, usage stats and hudr

Status: **shipped 2026-12-12.** The custom `statusline_command` path and the
in-process hudr bar are live. hudr's renderer is the **default** status row
(`statusbar_renderer = "hudr"`), and the built-in section layout is the
`statusbar_renderer = "native"` opt-out; `statusline_command` outranks both. A
hudr row is one row and publishes no click targets (the clickable `bg N` count
belongs to the native bar), and a hudr `wrap` layout is not used yet. What
remains — hudr learning the flat payload keys, the custom command's
process-group kill — is in the [backlog](../backlog.md).

## What is wanted

Two capabilities, shipped together because they share one payload:

1. **A custom status-line command**, like Claude Code's and Antigravity's
   `statusLine`: hrdr writes a JSON state document to the command's stdin, reads
   its stdout (ANSI) and renders that as the status line. The command owns
   parsing, layout and colour.
2. **Provider usage and cost**, surfaced in that payload: tokens in/out, cache
   read/write, estimated USD and whether it is a floor, plus whatever the
   provider reports beyond per-call usage (quota / rate-limit windows where the
   API exposes them).

`kryptic-sh/hudr` is the native implementation and the first consumer: its
library ingests the payload's token/context keys and reads `cost`/`vim`/
`subagents` in its own shapes (see the payload section below), and its `render`
returns the ANSI bar.

## What exists today (verified 2026-12-12)

- **The status bar.** `StatusInputs` / `status_sections` / `StatusRole`
  (`crates/hrdr-app/src/status.rs`) build the built-in bar in-process;
  `draw_statusbar` publishes a hit rect for the running-command count that
  `App::on_mouse` dispatches. Modes are `none | truncate | wrap` (`statusbar` /
  `--statusbar`), and `statusbar_renderer` (`hudr` default, `native` opt-out)
  picks what draws the row.
- **Usage.** `AgentUsage` (`crates/hrdr-agent/src/usage.rs`) already accumulates
  `tokens_in`, `tokens_out`, `cache_read_tokens`, `cache_write_tokens`,
  `cache_measured_tokens`, `cost_usd`, `cost_partial`, and last-call/context
  figures. `hrdr-llm`'s backends map provider usage (Anthropic message deltas,
  OpenAI `stream_options.include_usage`, Codex) into `hrdr_llm::Usage`, and
  `hrdr-llm::catalog::ModelCost::call_cost` prices a call from the models.dev
  catalog, flagging unpriced calls.
- **hudr** (0.4.2, crates.io): `pub mod state/config/render/segments/theme`;
  `state::ingest_bytes(&[u8]) -> HudState`, `config::Config::load_from`,
  `render::render(&HudState, &Config, width) -> String` (ANSI, truncate/wrap,
  priority drop), and public `segments::build_segments`/`StyledRun`/`Style`.
  `HudState` already carries `tokens_in/out`, `ctx_used/window`, `cost_usd`,
  `quota`, `subagents_*`, `task_count`, `sandbox`, `session_name`, `ttft_secs`,
  `vim_mode`, `terminal_width`, and auto-compaction thresholds. The bar relies
  on `HudInput::background_running` and `HudState::subagents_reported` from
  0.4.2: the running-command count reaches the renderer, and a reported `0`
  draws the robot rather than hiding the segment.
- **hudr's dependency split** (in progress): clap/clap_complete/
  clap_complete_nushell/clap_mangen/toml_edit move behind a default-on `cli`
  feature, so hrdr can depend with `default-features = false`.

## Payload

One JSON document, the flat shape hudr's hrdr adapter consumes, written
identically for both paths. The flat keys are **canonical**; the nested `cost` /
`vim` / `subagents` shapes below are hudr-compatibility keys, emitted only when
their figure is known — except the sub-agent list, whose counts are always
known:

```json
{
  "product": "hrdr",
  "dir": "/abs/cwd",
  "branch": "main",
  "session": "hrdr",
  "provider": "anthropic",
  "model": "claude-sonnet-4-6",
  "effort": "high",
  "sandbox": "Write",
  "vim_mode": "normal",
  "tokens_in": 1200,
  "tokens_out": 90,
  "ctx_used": 900,
  "context_window": 200000,
  "auto_compact_enabled": true,
  "compaction_reserved": 33000,
  "auto_compact_at": 167000,
  "cost_usd": 0.42,
  "cost_partial": false,
  "cache_read_tokens": 800,
  "cache_write_tokens": 120,
  "subagents_running": 1,
  "background_running": 0,
  "subagents_total": 2,
  "task_count": 3,
  "ttft": 1.5,
  "terminal_width": 120,
  "agent_state": "working",
  "cost": { "total_usd": 0.42 },
  "vim": { "mode": "normal" },
  "subagents": [{ "status": "running" }, { "status": "idle" }]
}
```

Unknown keys are ignored by the consumer; the document is versioned implicitly
by `product` and additive changes only. `terminal_width` is the status row's
content width — the terminal's columns less the bar's padding — because that,
not the terminal, is the room the line has.

**Why both shapes.** hudr 0.4.2's ingester (verified 2026-12-12 against its
checked-in hrdr adapter) reads `cost.total_usd`, `vim.mode` and
`subagents[*].status` (matched case-insensitively against `running`), not this
document's flat `cost_usd`, `vim_mode` and `subagents_*`; it takes no `cache_*`
keys at all. So the payload carries both: the flat keys stay canonical and the
nested objects are a shim, emitted only when they carry something real — `cost`
only when a call has been priced (`cost_usd > 0`; a zero with `cost_partial`
means "unknown", not "free"), `vim` only when the input pane has vim modes, and
`subagents` always, because its counts are always known (running entries first,
then idle; an empty list at zero, which hudr renders as a reported zero).
Omitting an unknown figure keeps hudr from rendering a zero, and both paths —
the custom command and hudr's in-process renderer — show the real figures today.
What remains is hudr learning the flat keys; see the backlog.

## Design

### Custom command path

- Config: `statusline_command = "hudr"` — top-level, beside the other UI keys
  (there is no `[ui]` table), a shell command string; `None` keeps the built-in
  bar. `$HRDR_STATUSLINE_COMMAND` and `--statusline-command` mirror it, like
  every other `UiConfig` knob.
- `statusline_interval_secs` (default 1, `0` = refresh only on events).
- Spawn through `sh -c` on Unix and `cmd /C` on Windows, stdin = payload, stdout
  = the line, stderr ignored (a failing command shows its last successful line
  plus a dim `status line failed` marker rather than breaking the TUI; a command
  that has never produced a line paints the reason in the native bar's place).
  Timeout: 2 s, then the child shell is killed. What that shell started is not
  (a backgrounded grandchild survives) — the backlog carries the
  process-group/Job-object fix.
- Refresh on: turn start/finish, usage change, sub-agent count change, cwd /
  session rename, terminal resize, and the interval ticker while a turn runs. No
  spawn while the app is not drawing (idle with nothing changed).
- The output is ANSI text; parse SGR (16/256/truecolour, bold/dim/italic/
  underline/reset; unknown sequences dropped) into ratatui `Span`s and render in
  the status row. One tested parser shared with the native path.
- **Interactivity is lost while a custom command renders the line** (no hit
  rects for `bg N` / the session group). Document it; keep the built-in bar as
  the default.

### Native path (hudr in-process)

- `hrdr` depends on `hudr` with `default-features = false` and, in the default
  status line, builds the same payload as a typed `hudr::HudInput` (no JSON
  round-trip — except the payload's `ttft` and its `branch` fallback, which are
  not mapped), calls `hudr::HudState::from_input` +
  `hudr::config::Config::load_from` + `hudr::render::render`, and paints the
  ANSI result through the same parser. The built-in section layout remains the
  fallback and the opt-out.
- This is the "native implementation" in the sense that the bundled renderer is
  hudr's: no fork, no `~/.config/hrdr` layout duplication, one theme source
  (`~/.config/hudr/config.toml`).
- **hrdr-side overrides:** a `[hudr]` table in hrdr's own `config.toml` applies
  on top of hudr's file (precedence: hrdr `[hudr]` > hudr's config file > hudr's
  defaults), so a project or session can pin a theme/layout without touching the
  shared hudr config. hrdr keeps the table as raw TOML and hudr owns the merge
  (`Config::apply_value`); hrdr must not duplicate hudr's schema, and a partial
  table must not reset unset keys to hudr's defaults.
- **Owner decision 2026-12-12:** hudr is the default bar, replacing the built-in
  section layout. The row therefore loses the clickable `bg N` count (the
  custom-command path already does); select-to-copy stays on `status_rect`.

### Usage stats

- Feed the payload from `AgentUsage` plus the chrome's context window; no new
  accounting for the per-call fields.
- Provider-reported extras, only where the API exposes them:
  - **Anthropic — shipped 2026-12-12** (order-of-work item 5). Every native
    Messages API response carries
    `anthropic-ratelimit-{requests,tokens,input-tokens,output-tokens}-{limit,remaining,reset}`;
    `hrdr_llm::RateLimits` parses them (the reset is RFC 3339, or a bare delta),
    the client keeps the **last successful response's** report, the round's
    `AgentEvent::Usage` carries it, and `AgentUsage::rate_limits` folds it in.
    The status line maps it into hudr's `quota` map — `remaining_fraction`
    (`remaining / limit`, clamped to `0.0..=1.0`), `reset_in_seconds`, and
    `disabled: false` — under the bucket names `requests`, `tokens`,
    `input-tokens` and `output-tokens`. A bucket the provider did not send is
    absent, malformed values are skipped, and a bucket with a zero limit is left
    out (no fraction to show). Note what these headers are **not**: they report
    per-model request/token windows, not the 5-hour / 7-day plan windows this
    section originally expected — those figures are not in the headers, and the
    payload does not invent them.
  - OpenAI: no account-usage endpoint is called today; the per-call `usage`
    object is the source, so `quota` is absent. Note the gap rather than
    scraping the dashboard.
  - Codex: `map_usage` already normalises its usage. The ChatGPT OAuth backend
    does send plan windows — `x-codex-*` response headers and a
    `codex.rate_limits` stream event — but hrdr does not read them yet; see
    [usage.md](../usage.md) and [plan 29](29-usage-subscriptions.md).
- `/cost` keeps its detailed view; the status line shows the compact form.

## Order of work

1. hudr: `cli` feature split (other repo; prerequisite).
2. hrdr: ANSI→spans parser + the JSON payload builder, with tests.
3. Custom command: config/env/flag, spawn/timeout/refresh, failure handling,
   tests through a fake command script.
4. In-process hudr mode — **shipped 2026-12-12** as
   `statusbar_renderer = "hudr"` (the default), with `native` as the opt-out.
   hrdr keeps the `[hudr]` table as raw TOML and lets hudr's
   `Config::apply_value` merge it.
5. Provider quota/rate-limit fields, per provider, behind "reported" checks —
   Anthropic shipped 2026-12-12 (see "Provider-reported extras"); Codex and ACP
   quota are [plan 29](29-usage-subscriptions.md).

## Traps

- Never block the UI thread on the command: spawn off-thread, poll the latest
  result, keep the previous line until a new one lands.
- Never render while holding the background/todo registry locks.
- A command that prints nothing or exits non-zero must not blank the bar.
- Windows: `cmd /C` quoting, and no `sh` assumption anywhere.
- ANSI parsing must be width-aware (`unicode-width`), matching how the rest of
  the TUI measures cells.
