# 29 — `/usage` for subscriptions and ACP agents

Status: **planned** — between tier 1 and tier 2 in the
[backlog priority order](../backlog.md#priority-order--decided-2026-12-20); the
release waits for it. Decisions recorded 2026-12-21.

## Goal

`/usage`, the status bar and a new `agent_usage` tool show subscription usage
windows for every subscription account that exposes them, and usage for agents
run over ACP, on one internal model. Where a provider exposes nothing, `/usage`
says so instead of showing a silent `Metered` card.

How usage sources work today, what each provider exposes, the decisions in full
and the declined sources are in [usage.md](../usage.md).

## Decisions (owner, 2026-12-21)

1. Adopt ACP's pools/meters shape as hrdr's internal usage model for every
   provider. Pre-1.0, no back-compat.
2. ChatGPT OAuth (Codex): read the `x-codex-*` response headers and the
   `codex.rate_limits` stream event only; never call the undocumented
   `wham/usage` endpoint.
3. OpenCode Go: capture the 429 `GoUsageLimitError` (limit exhausted and its
   reset time); otherwise label it "no remote usage source". **Reopened:** the
   decision assumed Go had no usage route, and it has one
   (`GET /zen/go/v1/usage`, [usage.md](../usage.md#opencode-go)). The 429
   capture stands either way; whether to read the route instead of labelling
   waits on the
   [backlog question](../backlog.md#behaviour-decisions-waiting-on-the-owner).
4. Claude Pro/Max subscription use and its usage stay ACP-only (`claude-acp`);
   no native Anthropic subscription sign-in.
5. ACP agents without quota support: tier and hrdr's local ledger only; never
   read a CLI's private files.
6. Refresh is event-driven (headers and ACP pushes as they arrive); `/usage`
   fetches live; `agent_usage` returns cached data with its age. No background
   timer poll.
7. An ACP agent's reported cost depends on its billing. On metered billing it is
   real spend and counts toward `max_cost`, the session cost and the spend
   ledger. On a subscription it is "API-equivalent": shown separately and not
   counted.
8. A per-provider config key, `billing = "subscription" | "metered"`, says how
   an ACP provider bills. `claude-acp` and `grok-acp` default to `subscription`.

## Prerequisite

The session-cost display, which has shipped: the status line and `/session` show
the session total whatever pane is focused, and per-agent cost comes from a
per-agent counter beside the shared one (`AgentUsage::own_cost_usd` and
`own_cost_partial`), with ACP turns unknown per agent unless a metered agent
reports its cost. S9 builds on that per-agent counter.

## Current state, in brief

Verified 2026-12-21; detail in [usage.md](../usage.md#how-usage-is-fed-today).

- The internal model is pools and meters (decision 1):
  `ProviderBilling::Subscription` and `ProviderBilling::Acp` carry `QuotaPool`s,
  and every snapshot names its `UsageSource`. Three producers so far: the
  ChatGPT OAuth card, whose Codex backend reads its `x-codex-*` headers and
  `codex.rate_limits` event into a `QuotaReport` (`codex_quota.rs`); an OpenCode
  Go client, which reads the limit a 429 `GoUsageLimitError` names
  (`go_quota.rs`, exhausted until its `Retry-After`, carried on
  `AgentEvent::Quota` since a refused call emits no `Usage`); both reach their
  card and the status-line `quota` map through `AgentUsage::quota`, Go's card
  through `apply_refusal_quota`; and ACP agents that advertise `quota` (the ACP
  quota client, [usage.md](../usage.md#acp-agents)).
- ACP cost has shipped: `usage_update.cost` is read as per-turn deltas and
  charged by the provider's `billing` key (decisions 7 and 8; see
  [usage.md](../usage.md#acp-cost-and-billing)). Its default for `gemini-acp`,
  `codex-acp` and a custom ACP provider is provisionally `metered`, an open
  question in the [backlog](../backlog.md).
- Every `/usage` card has a `remote usage:` row naming its source or saying hrdr
  reads none, in neutral words unless a fact says more: `go` and `zen` "not read
  yet", naming the usage route each documents; `command-code` "none documented";
  each linking its console. An ACP agent without quota says "tier and ledger
  only", and OpenRouter's card shows `usage_daily` (this key's spend) as
  today's.
- OpenCode now documents a Go usage route (`GET /inference/go/v1/usage`;
  [usage.md](../usage.md#opencode-go)), found after decision 3 was made; hrdr
  does not read it
  ([owner decision in the backlog](../backlog.md#behaviour-decisions-waiting-on-the-owner)).
- The status bar renders with hudr 0.5, whose `[segments.quota] gauge` is set
  through hrdr's `[hudr]` table, and the status-line `quota` map keys a meter by
  its id, or by `pool/meter` when an earlier pool took the id
  (`hrdr_app::quota_from_pools`).

## Slices

Each slice is one coder/reviewer slice, testable offline. Order: S0, S9 (S5, ACP
cost and token usage, has shipped). (S3, the `wham/usage` poll, is declined —
decision 2; S10, hub carriage, lives in [plan 21](21-hub-tui-parity.md).)

### S0 — Docs own the usage topic

- `docs/usage.md` owns usage sources, the provider facts, the decisions and the
  declined sources; `providers.md` § Usage sources points at it; plan 05's
  Codex-headers claim is corrected; this plan and its index line exist; the
  backlog's usage entries point at their slices.
- Test: none (docs); `prettier --check` on the touched files.
- Done when: the above lands and every usage-related backlog entry is either a
  pointer to a slice here or listed as out of scope in the coverage table below.

### S9 — `agent_usage` tool and one shared report

- Move the `/usage` formatting out of the TUI into `hrdr-app` or `hrdr-agent`
  (one usage report both `/usage` and the tool call).
- Register a read-only `agent_usage` tool, the way `models` is registered,
  returning the cached snapshots with each one's age (decision 6): no network
  call inside a turn.
- Never include keys or tokens; report errors and staleness explicitly.
- Test: a tool unit test over a fixture snapshot; a check that no secret from
  the config appears in the output; the TUI page and the tool render the same
  report.
- Done when: the main agent can call `agent_usage` and gets the same figures the
  `/usage` page shows, marked with their age.

## Coverage

Every usage-related backlog entry and plan item, re-verified 2026-12-21.

| Backlog entry or plan item                                                                                                              | Covered by                                                                                                                     |
| --------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| "`agent_usage` tool: expose `/usage` data to the orchestrator/main agent"                                                               | S9                                                                                                                             |
| "Command Code cache-auto"                                                                                                               | Out of scope: prompt-cache detection, not usage; stays in the backlog                                                          |
| Tier-3 lines "`agent_usage` tool; OpenCode Go usage limits and Command Code … usage in `/usage`" and "hudr 0.5 quota gauge integration" | S9; moved into the "Between tiers 1 and 2" block                                                                               |
| "OpenAI OAuth usage-dashboard parity" (Older open items, and its Questions-for-the-owner index line)                                    | Out of scope: how hrdr's traffic appears in OpenAI's dashboard, not usage hrdr shows; blocked on a subscription                |
| "hudr status-line leftovers": flat keys, `wrap` layout, hudr config refresh                                                             | Out of scope: status-row rendering, not usage data                                                                             |
| "TUI hub forwarding drops event kinds and sub-agent events" (`Usage` drops cache, reasoning, `cost_partial`, `rate_limits`)             | [Plan 21](21-hub-tui-parity.md) Slice 3 (tier 2), carrying the quota-pool snapshot rather than `RateLimits`                    |
| Plan 21 remote `/usage`                                                                                                                 | Plan 21 Slice 12, reusing S9's report                                                                                          |
| Plan 05's false Codex-headers claim                                                                                                     | S0 (corrected in place; the plan's deletion is tier 2 item 12)                                                                 |
| Plan 05 order-of-work item 5, "provider quota/rate-limit fields, per provider"                                                          | Codex and ACP agents shipped                                                                                                   |
| Plan 14's unmet promises (deleted plan): Claude/Codex OAuth windows                                                                     | Codex and Claude (through `claude-acp`, decision 4) shipped                                                                    |
| Plan 14's unmet promise: map ACP `usage_update` / `AcpUsage` into the snapshot                                                          | ACP cost shipped ([usage.md](../usage.md#acp-cost-and-billing))                                                                |
| "Grok (xAI) provider and CLI support", `grok-acp` subscription usage                                                                    | The ACP quota client covers it once the preset exists, if `grok-acp` advertises `quota` (not checked); the preset stays tier 3 |
| `providers.md` § Usage sources                                                                                                          | S0 (moved to `usage.md`)                                                                                                       |
