# Enforce `max_cost` on a metered ACP agent: refuse one that reports no cost, and stop a turn at the cap

Raised 2026-12-21.

**Open:** two related `max_cost` gaps for metered ACP agents:

- Refuse a metered ACP agent that reports no cost under `max_cost` without
  `allow_unpriced`, as a native unpriced model is in `budget_preflight`. Today
  `Agent::budget_cap_check` lets it run and the turn only marks the session
  total a floor (`cost_partial`); Gemini CLI never reports a cost. Need a way to
  know before the turn that the agent reports no cost (a prior turn without one,
  or the preset).
- Stop a metered ACP turn at the cap mid-turn: `max_cost` is checked once per
  ACP turn, before its prompt (`budget_cap_check` in `run_acp_turn`), so a turn
  that starts under the cap runs to its end whatever its agent spends. Each
  `usage_update` cost is charged as it arrives
  (`acp::cost::AcpTurnCost::report`), so the turn could send `session/cancel`
  once the running total crosses the cap. Open: whether a cancelled turn's
  partial output is kept, and the error the user sees.

**What it takes:** preflight detection and refusal, per-update check and cancel,
partial-output and error decisions, and tests; detail in
`docs/usage.md#acp-cost-and-billing` and `#decisions-owner-2026-12-21`.

**Evidence:** `crates/hrdr-agent/src/turn_loop/acp.rs`,
`crates/hrdr-agent/src/acp/cost.rs`, `crates/hrdr-agent/src/budget.rs`.
