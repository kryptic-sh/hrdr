# Usage and quota sources

Where hrdr's usage, cost and quota figures come from, what each provider
exposes, the decisions made about them, and the sources considered and declined.
Open work is in [plan 29](plan/29-usage-subscriptions.md) and the
[backlog](backlog.md).

## How `/usage` is fed today

Verified against the tree on 2026-12-21.

- **Types** live in `crates/hrdr-agent/src/provider_usage.rs` and are
  re-exported from `hrdr-app`. `ProviderUsageSnapshot` holds `provider`,
  `auth_kind` (`ProviderAuthKind`: `OAuth`, `ApiKey`, `Acp`, `Local`),
  `billing`, weekly and monthly `PeriodTotals`, `source`, `fetched_at` and
  `error`. `ProviderBilling` is `Subscription { tier, pools }`,
  `Prepaid { balances }`, `Metered` or `Acp { tier, pools }`.
- **Pools and meters** follow the ACP quota RFD's shape (below), in hrdr's
  names. A `QuotaPool` is `id`, optional `label`, `description` and `url`,
  `state` (`QuotaPoolState`: `available`, `exhausted`, `unavailable`; a state
  hrdr does not know decodes as `unavailable`) and `meters`. A `QuotaMeter` is
  `id` and optional `label`, `used_pct`, `used`, `limit`, `remaining`, `unit`,
  `window_secs`, `resets_at` (Unix seconds) and `status` (`QuotaMeterStatus`:
  `ok`, `warning`, `exceeded`, or `unknown` for a status hrdr does not know,
  which is shown as neutral). `QuotaMeter::percent_used` is `used_pct`, else
  `used / limit`. `UsageSource` says where the remote figures came from:
  `response_headers`, `stream_event`, `acp`, `too_many_requests` (a 429),
  `http_fetch` or `none`. Snapshots are held in memory only
  (`App::provider_usage`), so changing their shape needs no migration.
- **The local ledger** is `usage_ledger_path()`
  (`$XDG_DATA_HOME/hrdr/usage-ledger.jsonl`), one `UsageLedgerEntry` per model
  call, appended by `Agent::record_usage_ledger` from the normal, compaction and
  ACP turn paths. `aggregate_usage_ledger_at` reads the trailing
  `USAGE_LEDGER_MAX_BYTES` and sums rolling `WEEK_WINDOW_SECS` and
  `MONTH_WINDOW_SECS` totals.
- **Collection** is `collect_connected_provider_usage`. Candidates are the
  configured model's provider, every `[providers.*]` entry, every
  `BUILTIN_PROVIDERS` entry with a key or OAuth login, every provider in the
  ledger, and every live ACP tier. ACP candidates become `Acp { tier }` with no
  pools; the ChatGPT OAuth login becomes `Subscription` with one pool mapped
  from the live `RateLimits` passed in, if any (`quota_pool_from_rate_limits`,
  source `response_headers`; none arrive today, below); `deepseek` calls
  `fetch_deepseek_balance` (`/user/balance`); `openrouter` calls
  `fetch_openrouter_key_usage` (`/api/v1/key`, `Prepaid` when `limit_remaining`
  is set, else `Metered`, with remote weekly/monthly USD used when larger than
  the ledger's); everything else is `Metered`. Fetches run at most
  `PROVIDER_USAGE_MAX_CONCURRENCY` at once under `PROVIDER_USAGE_HTTP_TIMEOUT`.
- **Live rate limits** come only from `RateLimits::from_headers`
  (`crates/hrdr-llm/src/ratelimit.rs`), which reads Anthropic's
  `anthropic-ratelimit-{requests,tokens,input-tokens,output-tokens}-*` headers
  and is called only by the native Anthropic backend. They reach
  `AgentUsage::rate_limits` through `AgentEvent::Usage`. These are per-model API
  rate limits, not plan windows. `quota_pool_from_rate_limits` maps them to one
  `rate_limits` pool, but collection calls it only with a ChatGPT-OAuth pane's
  limits, which Codex never fills (below), so no real session has a pool yet.
- **The TUI** (`crates/hrdr-tui/src/app/commands.rs`): `usage_cmd` opens the
  page at once and starts `spawn_provider_usage_refresh`; `r` calls
  `refresh_provider_usage`. `live_oauth_rate_limits` takes `rate_limits` from a
  ChatGPT-OAuth pane, preferring the active pane, then the main pane, then the
  sub-agents in order, and `collect_live_acp_tiers` reads `Agent::acp_tier` per
  pane with `try_lock`. `focused_provider_quota` feeds the status-line `quota`
  map (the focused pane's live `rate_limits`, else every meter of its cached
  pools keyed by meter id, the first pool to use an id keeping it, and a meter
  of an unavailable pool marked `disabled`), and `focused_provider_usage_badge`
  the native bar's badge (the tier, the first two meters with a share used, and
  the worst of an exhausted pool, an `exceeded` or a `warning` meter, leaving
  out unavailable pools as hudr hides their buckets). `render_usage_page` lists
  every pool and meter.

### Gaps in today's behaviour

- **ChatGPT OAuth windows are always empty.** The Codex backend
  (`crates/hrdr-llm/src/codex.rs`) never fills the client's `rate_limits` slot
  and its SSE `map_event` drops unknown event types, so the OAuth card shows no
  windows. The test
  `collect_connected_provider_usage_combines_oauth_prepaid_acp_and_ledger`
  injects `RateLimits` by hand, so it does not catch this.
- **ACP turns carry no cost and no quota.** `run_acp_turn` sends
  `cost_usd: None` and `rate_limits: None`, and records no cost in the ledger.
  `SessionUpdate::UsageUpdate` parses `used`, `size` and `_meta` only, not
  `cost`. The ACP reader loop in `acp/mod.rs` handles the `session/update`
  notification and drops every other notification.
- **The ACP tier** is read from `_meta.antigravity.tier` only (`acp_tier()` on
  `SessionNewResult` / `SessionLoadResult`).

## Sources by provider

| Provider                          | Billing                            | Source that exists                                                                             | hrdr reads it                     |
| --------------------------------- | ---------------------------------- | ---------------------------------------------------------------------------------------------- | --------------------------------- |
| `claude` (API key)                | metered                            | `anthropic-ratelimit-*` headers (API rate limits, not plan windows)                            | yes                               |
| Claude Pro/Max                    | subscription                       | `claude-acp` over ACP `quota/status` (below)                                                   | no                                |
| `openai` (API key)                | metered                            | none for plan windows                                                                          | ledger only                       |
| `openai` on ChatGPT OAuth (Codex) | subscription                       | `x-codex-*` response headers and the `codex.rate_limits` SSE event (below)                     | no                                |
| `go` (OpenCode Go)                | subscription (5h, weekly, monthly) | no usage route; a 429 `GoUsageLimitError` when a limit is exhausted (below)                    | no                                |
| `zen` (OpenCode Zen)              | not verified                       | none known                                                                                     | ledger only                       |
| `command-code`                    | credits                            | none (below)                                                                                   | ledger only                       |
| `deepseek`                        | prepaid                            | `GET /user/balance`                                                                            | yes                               |
| `openrouter`                      | prepaid or metered                 | `GET /api/v1/key` (`usage_daily` is fetched but not shown)                                     | yes                               |
| `local`                           | none                               | none                                                                                           | ledger only                       |
| ACP presets and `kind = "acp"`    | per agent                          | ACP `usage_update` (context size, cost) and, where the agent advertises it, ACP `quota/status` | context size and token usage only |

### ChatGPT OAuth (Codex)

Verified in `openai/codex` at `ad29dc197a`
(`codex-rs/codex-api/src/rate_limits.rs`); OpenAI does not document these.

- **Headers**, per limit family:
  `x-codex-primary-{used-percent,window-minutes,reset-at}` and the same for
  `secondary`, plus `x-codex-limit-name`. Other metered limits arrive as further
  families named by their limit id (`x-<limit_id>-primary-…`;
  `parse_all_rate_limits` collects them). Credits are
  `x-codex-credits-{has-credits,unlimited,balance}`.
  `x-codex-rate-limit-reached-type` says which limit was hit.
- **SSE event** `{"type": "codex.rate_limits", …}` carries `plan_type`,
  `rate_limits` with `primary` / `secondary` windows (`used_percent`,
  `window_minutes`, `reset_at`), `credits` (`has_credits`, `unlimited`,
  `balance`) and `limit_name` (`parse_rate_limit_event`).
- Both arrive only with a model response, so nothing is known before the first
  turn of a session.

### OpenCode Go

The 5-hour, weekly and monthly windows are computed by OpenCode's console from
`LiteTable` via `queryLiteSubscription`
(`packages/console/core/src/subscription.ts`), behind the console's session
cookie. The model API `/zen/go/v1/*` exposes no usage route, only a 429
`GoUsageLimitError` carrying `Retry-After` and `metadata.limitName`.

### Command Code

Command Code bills credits in its Studio console and exposes no usage route, so
`/usage` shows local ledger totals only.

### ACP agents

- **`usage_update`** (ACP Session Context Size and Cost RFD) carries `used`,
  `size` and an optional `cost {amount, currency}`, the cumulative session cost
  including descendant sessions. `claude-agent-acp` sends `cost` from its v2
  core (`src/v2/reports.ts`,
  `cost: { amount: total_cost_usd, currency: "USD" }`). Whether its v1 core,
  which hrdr speaks (`ACP_PROTOCOL_VERSION = 1`), also sends `cost` was not
  verified.
- **`token_usage`** is a draft session update (end-turn token usage RFD) that
  would replace the unstable `PromptResponse.usage`, which hrdr reads today as
  `SessionPromptResult.usage`. Not verified against a shipping agent.
- **Quotas and Limits RFD** (unstable, behind `unstable_quota` in both schema
  versions since 2026-12-07; stabilises after two agents and one client ship
  it):
  - The agent advertises `quota: {}` in its `initialize` capabilities
    (`agentCapabilities` in v1). There is no client capability. A client must
    not call `quota/status` unless the agent advertised it.
  - `quota/status` (request, no session) returns a snapshot;
    `quota/status_update` (notification) pushes a full replacement snapshot. One
    snapshot per connection; it is not session history and is never replayed.
  - A snapshot is `pools[]`. A pool is `poolId`, optional `label`,
    `description`, `url`, `state` (`available` | `exhausted` | `unavailable`;
    unknown values are treated as `unavailable`) and `meters[]`. A meter is
    `meterId`, optional `label`, `usedPercent`, `used`, `limit`, `remaining`,
    `unit` (ISO 4217 code or a lowercase unit), `window` (ISO 8601 duration),
    `resetsAt` (RFC 3339) and `status` (`ok` | `warning` | `exceeded`). Agents
    must not invent values the provider did not report.
  - Error `-32003` (Quota exceeded) carries `QuotaExceededErrorData` naming the
    pool, the meter and the reset time.
- **`claude-agent-acp`** implements `quota/status`, `quota/status_update` and
  `-32003` (`src/quota-status.ts`; release v0.118.1, 2026-12-16): a `plan` pool
  with `five_hour` (`PT5H`) and `seven_day` (`P7D`) meters, per-model weekly
  pools and an `extra_usage` pool.
- **Nothing an agent sends tells hrdr how it bills.** `AcpServerSpec` holds only
  the spawn command, and ACP pool ids are agent-chosen and not to be
  interpreted, so a `plan` pool is no evidence of a subscription.
- Whether `agy`, `gemini-acp`, `codex-acp`, `opencode-acp` or `command-code-acp`
  advertise `quota` was not checked. The RFD's own survey lists OpenCode as
  having no structured quota, and its plan names Claude Code, Codex and Gemini
  CLI adapters as the ones to map.

## Decisions (owner, 2026-12-21)

- **One internal model shaped like ACP's pools and meters** for every provider,
  replacing the flat quota windows `ProviderBilling` used to carry. It is a
  superset of every source above, and nothing persists the snapshot, so pre-1.0
  it is a clean break with no back-compat.
- **ChatGPT OAuth reads the passive sources only:** the `x-codex-*` headers and
  the `codex.rate_limits` event. See the declined poll below.
- **OpenCode Go** records the 429 `GoUsageLimitError` (the limit exhausted and
  its reset time) and is otherwise labelled as having no remote usage source.
- **Claude Pro/Max subscription use, and its usage, stay ACP-only**, through
  `claude-acp`; hrdr has no native Anthropic subscription sign-in. hrdr's only
  OAuth provider kind is `ResolvedProviderKind::ChatGptOAuth`, and subscription
  access to a vendor's models goes through that vendor's own unmodified CLI over
  ACP, as with Gemini ([providers.md](providers.md#gemini-oauth-policy)). The
  native alternatives — `GET api.anthropic.com/api/oauth/usage` and the
  `anthropic-ratelimit-unified-*` headers — exist only for OAuth tokens and are
  undocumented (known from community crates only), while `claude-agent-acp`
  reports the same windows through a documented protocol.
- **ACP agents without the `quota` capability** show their tier and hrdr's local
  ledger only. hrdr never reads a CLI's private files for usage.
- **Refresh is event-driven.** Headers and ACP pushes update the snapshot as
  they arrive; `/usage` fetches live; the `agent_usage` tool returns cached data
  with its age. There is no background timer poll.
- **An ACP agent's reported cost counts when the agent runs on metered
  billing**, because it is real spend: it goes toward `max_cost`, the session
  cost and the spend ledger. Only a subscription run's figure is
  "API-equivalent", shown separately and not counted.
- **A per-provider config key, `billing = "subscription" | "metered"`, says how
  an ACP provider bills.** `claude-acp` and `grok-acp` default to
  `subscription`. The other presets' defaults and a keyless custom provider are
  open in [plan 29](plan/29-usage-subscriptions.md).
- **Session cost display.** The status line, `/session` and `/usage` show the
  session total whatever pane is focused. Per-agent cost comes from a per-agent
  counter kept beside the shared session counter; an ACP turn's per-agent cost
  is shown as unknown, not zero. The fact behind it: every agent in a session
  charges one shared counter, held on `AgentRegistry`
  (`AgentRegistry::session_spend`) and handed to each sub-agent as its
  `cost_total` (`delegation.rs`), so `max_cost` already counts sub-agent spend.
  The per-agent counter is `AgentUsage::own_cost_usd` and `own_cost_partial`.

## Considered and declined

- **Polling `chatgpt.com/backend-api/wham/usage`** with the user's OAuth token
  and `ChatGPT-Account-Id`, so `/usage` would show Codex windows before the
  first turn (declined 2026-12-21). The endpoint is undocumented and private to
  OpenAI's own client, and calling it with the user's token is the same exposure
  the blocked OpenAI dashboard-parity item is careful about; the headers and the
  stream event carry the same windows with every response.
- **Reading OpenCode Go's console** with a browser session cookie the user
  pastes (declined 2026-12-21): a server function behind cookie auth, not an
  API, and a session cookie is a credential hrdr should not hold.
- **Reading an ACP agent's underlying CLI state** (for example Codex rollout
  files or Claude Code's cache) for agents without `quota` (declined
  2026-12-21): private, per-vendor and brittle.
- **A native Anthropic subscription sign-in** for Claude Pro/Max usage (declined
  2026-12-21); see the decision above.
