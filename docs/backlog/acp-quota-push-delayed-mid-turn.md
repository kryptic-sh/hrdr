# An ACP quota push that arrives mid-turn shows only after the turn

Raised 2026-12-21.

**Open:** the status bar reads a pane's live ACP snapshot through
`Agent::acp_quota` with `try_lock` (`focused_quota_billing` in
`crates/hrdr-tui/src/app/commands/usage_view.rs`), and a running turn holds the
agent's lock, so a `quota/status_update` landing mid-turn reaches the bar only
when the turn ends. For the same reason a busy pane contributes no ACP source to
a `/usage` refresh (`collect_live_acp_quota`): its card falls back to the
provider's ledger totals.

**What it takes:** hold each pane's `AcpQuota` handle (tier and connection)
outside the agent lock — for example taken when the ACP session starts and kept
by the TUI per pane — so reading and refreshing quota never waits on the turn;
topic doc `docs/usage.md#acp-agents`.
