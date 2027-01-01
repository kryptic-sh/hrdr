# The hudr status row shows no cost or balance

2027-01-01

Owner request (2027-01-01): when the provider is not on a subscription, the hudr
status bar should show usage in dollars (fiat) — the session's usage and the
available balance for prepaid API usage, and the current billing-cycle usage for
auto-billed usage.

**Where it fits:** the status row is drawn from
`crates/hrdr-tui/src/ui/status.rs` with the hudr renderer; the session's spend
already exists in the usage ledger and the status-line payload (`cost_usd`,
per-turn and session totals).

**Open:** which usage figures each provider exposes (prepaid balance against
auto-billed cycle spend — some need a provider call, not just the local ledger),
and how the row reads when the figure is unknown or unpriced. Design to pin
first: config or provider flag for the billing mode, the row's wording and
units, and whether a provider lookup is allowed on the UI thread.

**What it would take:** the status-row fields and formatting, the provider
readings behind them, tests beside the existing status row tests, and the docs
(`docs/tui.md`, the hudr renderer notes).

**Evidence:** `crates/hrdr-tui/src/ui/status.rs`,
`docs/backlog/hudr-status-row.md` (the row's existing compatibility shapes).
