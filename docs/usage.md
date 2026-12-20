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
  names, and live in `crates/hrdr-llm/src/quota.rs` (re-exported from
  `hrdr-agent` and `hrdr-app`) because a backend fills them. A `QuotaPool` is
  `id`, optional `label`, `description` and `url`, an optional `state`
  (`QuotaPoolState`: `available`, `exhausted`, `unavailable`; a state hrdr does
  not know decodes as `unavailable`, and an absent one stays `None`, unknown,
  shown like `available`: no state word, meters counted, not disabled) and
  `meters`. A `QuotaMeter` is `id` and optional `label`, `used_pct`, `used`,
  `limit`, `remaining`, `unit`, `window_secs`, `resets_at` (Unix seconds) and
  `status` (`QuotaMeterStatus`: `ok`, `warning`, `exceeded`, or `unknown` for a
  status hrdr does not know, which is shown as neutral).
  `QuotaMeter::percent_used` is `used_pct`, else `used / limit`. `UsageSource`
  says where the remote figures came from: `response_headers`, `stream_event`,
  `acp`, `too_many_requests` (a 429), `http_fetch` or `none`. A `QuotaReport` is
  what a backend reads off a model response: `source`, `received_at`, `tier` and
  `pools`. Snapshots and reports are held in memory only (`App::provider_usage`,
  `AgentUsage::quota`), so changing their shape needs no migration.
- **The local ledger** is `usage_ledger_path()`
  (`$XDG_DATA_HOME/hrdr/usage-ledger.jsonl`), one `UsageLedgerEntry` per model
  call, appended by `Agent::record_usage_ledger` from the normal, compaction and
  ACP turn paths. `aggregate_usage_ledger_at` reads the trailing
  `USAGE_LEDGER_MAX_BYTES` and sums rolling `WEEK_WINDOW_SECS` and
  `MONTH_WINDOW_SECS` totals.
- **Collection** is `collect_connected_provider_usage`. Candidates are the
  configured model's provider, every `[providers.*]` entry, every
  `BUILTIN_PROVIDERS` entry with a key or OAuth login, every provider in the
  ledger, and every live ACP session. An ACP candidate becomes
  `Acp { tier, pools }` from its live session (`AcpLiveQuota`: the tier, the
  pools, when they arrived and any error; see ACP agents below, and
  `ProviderUsageSnapshot::apply_acp_live`), with source `acp` when the agent
  reports quota or the request for it failed; the ChatGPT OAuth login becomes
  `Subscription` with the tier and pools of the live Codex `QuotaReport` passed
  in, if any, its `source` and `fetched_at` the report's own (`response_headers`
  or `stream_event`, and when it arrived), nothing fetched; `deepseek` calls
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
  rate limits, not plan windows, and no usage card is built from them; the
  status line shows them as they are.
- **Live Codex quota** comes from `crates/hrdr-llm/src/codex_quota.rs`. The
  Codex backend replaces the client's quota slot with `codex_quota_from_headers`
  on every successful response, before its body is read (a response without
  quota headers clears it), and folds each `codex.rate_limits` stream event into
  it with `QuotaReport::merge`, which replaces the pools the event names and
  keeps the others. `Client::quota_report` reads the slot after the call, and
  the report reaches `AgentUsage::quota` through `AgentEvent::Usage`, beside
  `rate_limits`. The mapping is under
  [ChatGPT OAuth (Codex)](#chatgpt-oauth-codex).
- **The TUI** (`crates/hrdr-tui/src/app/commands.rs`): `usage_cmd` opens the
  page at once and starts `spawn_provider_usage_refresh`; `r` calls
  `refresh_provider_usage`. `live_oauth_quota` takes `quota` from a
  ChatGPT-OAuth pane, preferring the active pane, then the main pane, then the
  sub-agents in order, and `collect_live_acp_quota` takes `Agent::acp_quota` per
  idle pane with `try_lock` (the first pane on a provider keeps it). The refresh
  runs the collection on what each ACP connection holds while it asks every
  agent for a fresh snapshot at once (`acp::quota::refresh_acp_quota`), then
  fills their cards with the answers (`apply_acp_refresh`), so it takes one
  timeout however many agents there are. `focused_provider_quota` feeds the
  status-line `quota` map (the focused pane's live `rate_limits`, else the pools
  of its live `quota`, else those of its idle agent's live ACP snapshot
  (`focused_quota_billing`), else its cached pools; pools become buckets through
  `quota_buckets`, every meter keyed by meter id, the first pool to use an id
  keeping it, and a meter of an unavailable pool marked `disabled`), and
  `focused_provider_usage_badge` the native bar's badge (from the focused pane's
  live `quota`, else its live ACP snapshot, else its cached snapshot, else its
  live `rate_limits`: the tier, the first two meters with a share used, and the
  worst of an exhausted pool, an `exceeded` or a `warning` meter, leaving out
  unavailable pools as hudr hides their buckets). Keying buckets by meter id
  alone means two pools' meters with the same id collide: a ChatGPT account's
  `codex` and `codex_other` limits both have `primary` and `secondary`, so only
  the first pool's (`codex`, the default) reach the bar while `/usage` lists
  both. The key shape for several pools is
  [plan 29](plan/29-usage-subscriptions.md) S8's to settle, against hudr 0.5's
  payload. `render_usage_page` lists every pool and meter.

### Gaps in today's behaviour

- **ACP turns carry no cost.** `run_acp_turn` sends `cost_usd: None` and
  `rate_limits: None`, and records no cost in the ledger.
  `SessionUpdate::UsageUpdate` parses `used`, `size` and `_meta` only, not
  `cost`. The ACP reader loop in `acp/mod.rs` handles `session/update` and
  `quota/status_update` and drops every other notification.
- **The ACP tier** is read from `_meta.antigravity.tier` only (`acp_tier()` on
  `SessionNewResult` / `SessionLoadResult`).
- **A refused Codex call reports no quota.** The `x-codex-*` headers are read
  only off a successful response, so while the account is blocked (a 429) the
  card and the bar keep the last successful reading, which can show a window
  short of its limit. Reading the limit off the 429 is the same capture
  [plan 29](plan/29-usage-subscriptions.md) S6 does for OpenCode Go.

## Sources by provider

| Provider                          | Billing                            | Source that exists                                                                             | hrdr reads it                       |
| --------------------------------- | ---------------------------------- | ---------------------------------------------------------------------------------------------- | ----------------------------------- |
| `claude` (API key)                | metered                            | `anthropic-ratelimit-*` headers (API rate limits, not plan windows)                            | yes                                 |
| Claude Pro/Max                    | subscription                       | `claude-acp` over ACP `quota/status` (below)                                                   | yes                                 |
| `openai` (API key)                | metered                            | none for plan windows                                                                          | ledger only                         |
| `openai` on ChatGPT OAuth (Codex) | subscription                       | `x-codex-*` response headers and the `codex.rate_limits` SSE event (below)                     | yes                                 |
| `go` (OpenCode Go)                | subscription (5h, weekly, monthly) | no usage route; a 429 `GoUsageLimitError` when a limit is exhausted (below)                    | no                                  |
| `zen` (OpenCode Zen)              | not verified                       | none known                                                                                     | ledger only                         |
| `command-code`                    | credits                            | none (below)                                                                                   | ledger only                         |
| `deepseek`                        | prepaid                            | `GET /user/balance`                                                                            | yes                                 |
| `openrouter`                      | prepaid or metered                 | `GET /api/v1/key` (`usage_daily` is fetched but not shown)                                     | yes                                 |
| `local`                           | none                               | none                                                                                           | ledger only                         |
| ACP presets and `kind = "acp"`    | per agent                          | ACP `usage_update` (context size, cost) and, where the agent advertises it, ACP `quota/status` | context size, token usage and quota |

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

hrdr reads both (`codex_quota.rs`) with Codex's rules: a window needs its
`used-percent` (a finite number), and a header window at `0` with no length and
no reset time is the server's placeholder, not a window; credits need both
flags. The event's limit id is `metered_limit_name`, else `limit_name`, else
`codex`; ids are lowercased with `-` read as `_` (`x-codex-other-…` is
`codex_other`). The mapping onto pools and meters is hrdr's:

- Each limit is a pool with the limit's id, labelled with its `-limit-name` when
  the headers send one (an event, which sends none, keeps the label the headers
  gave). Its state is `exhausted` when a window is at 100% or more, else
  `available`; meters carry no `status`, since Codex sends none.
- `primary` and `secondary` are meters with those ids: `used_pct`, `window_secs`
  (`window-minutes` × 60) labelled by the length (`5h`, `7d`), and `resets_at`.
  A zero or negative length or reset time is no figure.
- The credits are a `credits` pool, `available` while the account has credits or
  they are unlimited (described as `unlimited`), else `unavailable` — a plan
  without credits has not run out of any — with a `balance` meter (`remaining`,
  unit `credits`) when a balance is sent.
- `plan_type` (event only) is the card's tier, trimmed and otherwise as sent
  (`plus`, `pro`, …); an empty one is no tier.
- `x-codex-rate-limit-reached-type` and `x-codex-promo-message` are not read.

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
- **Quotas and Limits RFD**
  ([`docs/rfds/quotas-and-limits.mdx`](https://github.com/agentclientprotocol/agent-client-protocol/blob/9bad8d0ed7069e60554b6eed9df1db296e2941ce/docs/rfds/quotas-and-limits.mdx),
  read at `9bad8d0`; unstable, behind `unstable_quota` in both schema versions
  since 2026-12-07; stabilises after two agents and one client ship it):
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
- **How hrdr speaks it** (`crates/hrdr-agent/src/acp/quota.rs` and the reader
  loop in `acp/mod.rs`):
  - `AcpClient::initialize` records the capability
    (`InitializeResult::supports_quota`). The session setup then sends one
    `quota/status` without waiting (`request_quota_status`); a `/usage` refresh
    sends another and waits up to `ACP_QUOTA_STATUS_TIMEOUT`
    (`AcpClient::quota_status`). Neither is sent to an agent that did not
    advertise `quota`.
  - The reader loop stores each `quota/status` reply and each
    `quota/status_update` push in the connection's one snapshot slot
    (`AcpClient::quota_snapshot`), whole, in the order they arrive. A failed
    `quota/status` reply, or a payload that is not a snapshot (`pools`, and each
    pool's `meters`, are required), empties it, so quota reads as unknown, as
    the RFD asks; a `quota/status` that times out leaves it as it was. A refresh
    that fails (`AcpQuota::refresh`) reports its error next to whatever the slot
    still holds. The slot lives with the connection, and `Agent::acp_quota` (the
    session's tier and its connection) is what `/usage` and the status bar read.
    A running turn holds the agent's lock, so a push that arrives mid-turn shows
    on the bar when the turn ends.
  - The wire structs keep ACP's names and map onto `QuotaPool` / `QuotaMeter`:
    `resetsAt` (RFC 3339) becomes Unix seconds, and `window` (an ISO 8601
    duration, parsed with jiff's `SpanParser`) becomes the seconds the span
    covers when it ends, in UTC, at the meter's `resetsAt` (or when the snapshot
    arrived, without one): `P1M` ending on 1 March is 28 days, ending on 1
    November 31. A value that does not parse is dropped, never guessed. A pool
    with no `state` keeps none (unknown); an unknown state reads as
    `unavailable` and an unknown status as `unknown`.
    - A `-32003` reply to `session/prompt` fails the turn with an error naming
      the agent's message, the pool and the meter (with their labels from the
      snapshot when it has them) and the reset time
      (`acp::quota::describe_quota_exceeded`). It is not treated as a broken
      transport: the turn's mode, commands and context window are applied and
      its open tool calls settled as failed, and the session and its snapshot
      stay for the next turn. hrdr speaks ACP v1, where the RFD has the error
      arrive only as the prompt's error response.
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
