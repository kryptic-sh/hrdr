# `/usage` rows: hide cost when nothing is priced; label OpenRouter calendar periods correctly

Raised 2026-12-21.

**Open:** two `/usage` display issues:

- Today every agent with no priced call shows `cost unknown` (`fmt_own_cost` in
  `usage_report.rs`), a local server included, while the session total shows
  nothing for a purely local session. Hide the cost on every row when nothing in
  the session was priced; keep `cost unknown` for an unpriced agent beside
  priced ones.
- OpenRouter's weekly and monthly spend are calendar periods shown as rolling
  ones: `collect_connected_provider_usage_with` replaces the card's ledger
  `weekly`/`monthly` `cost_usd` with `/api/v1/key`'s
  `usage_weekly`/`usage_monthly` when larger, and `render_usage_page` labels
  them `7d`/`30d`. OpenRouter defines them as the current UTC week (from Monday)
  and the current UTC month
  ([limits docs](https://openrouter.ai/docs/api-reference/limits)), and as this
  key's spend, so the figure and its label disagree (and the token counts beside
  them stay the ledger's rolling ones). Options: show them as their own "this
  week (UTC)" / "this month (UTC)" rows beside the ledger's rolling totals, as
  `today_cost_usd` is, or drop them. Not fixed.

**What it takes:** session-level priced flag with row formatting and tests; a
decision and card/formatting change for OpenRouter; detail in `docs/usage.md`.

**Evidence:** `crates/hrdr-agent/src/usage_report.rs`,
`crates/hrdr-agent/src/provider_catalog.rs`,
`crates/hrdr-tui/src/app/commands/usage_view.rs`.
