# Usage and quota sources

Where hrdr's usage, cost and quota figures come from, what each provider
exposes, the decisions made about them, and the sources considered and declined.
Open work is in the [backlog](backlog/README.md).

## How `/usage` is fed today

Verified against the tree on 2027-01-01.

- **Types** live in `crates/hrdr-agent/src/provider_usage.rs` and are
  re-exported from `hrdr-app`. `ProviderUsageSnapshot` holds `provider`,
  `auth_kind` (`ProviderAuthKind`: `OAuth`, `ApiKey`, `Acp`, `Local`),
  `billing`, weekly and monthly `PeriodTotals`, `source`, `fetched_at`, `error`,
  `today_cost_usd` (OpenRouter's `usage_daily`: this API key's spend so far in
  the current UTC day, not the account's), `console_url` and `usage_route`.
  `source` is the remote source hrdr reads for the provider whether or not
  anything has arrived from it (`fetched_at` is `None` until something has), and
  `none` for a provider hrdr reads no remote source from. `usage_route`
  (`UsageRoute`) is what is known of the provider's usage route beside that:
  `unread { url, note }`, a documented route hrdr does not read yet (reading it
  later replaces both), or `none_documented`; absent, nothing is known, and the
  card claims nothing either way. `ProviderBilling` is
  `Subscription { tier, pools }`, `Prepaid { balances }`, `Metered` or
  `Acp { tier, pools, billing, session_cost }` (the provider's `AcpBilling` and
  the live session's reported cost per currency; see
  [ACP cost and billing](#acp-cost-and-billing)).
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
  what a backend reads off a model response, or off the refusal of one:
  `source`, `received_at`, `tier` and `pools`. `QuotaPool::lapsed` is an
  exhausted pool whose every meter's `resets_at` has passed; the TUI leaves such
  a pool off the page, the `quota` map and the badge, whatever its source (a
  Codex response, an ACP agent's snapshot or a 429). Snapshots and reports are
  held in memory only (`App::provider_usage`, `AgentUsage::quota`), so changing
  their shape needs no migration.
- **The local ledger** is `usage_ledger_path()`
  (`$XDG_DATA_HOME/hrdr/usage-ledger.jsonl`), one `UsageLedgerEntry` per model
  call, appended by `Agent::record_usage_ledger` from the normal, compaction and
  ACP turn paths (an ACP turn's `cost_usd` only on a `metered` provider).
  `aggregate_usage_ledger_at` reads the trailing `USAGE_LEDGER_MAX_BYTES` and
  sums rolling `WEEK_WINDOW_SECS` and `MONTH_WINDOW_SECS` totals.
- **Collection** is `collect_connected_provider_usage`. Candidates are the
  configured model's provider, every `[providers.*]` entry, every
  `BUILTIN_PROVIDERS` entry with a key or OAuth login, every provider in the
  ledger, and every live ACP session. An ACP candidate becomes
  `Acp { tier, pools }` from its live session (`AcpLiveQuota`: the tier, the
  pools, when they arrived and any error; see ACP agents below, and
  `ProviderUsageSnapshot::apply_acp_live`), with source `acp` when the agent
  reports quota or the request for it failed, and its billing and where it was
  resolved from the live session (the detected auth kind included), else the
  provider's config (configured or preset default); the ChatGPT OAuth login
  becomes `Subscription` with the tier and pools of the live Codex `QuotaReport`
  passed in, if any, its `source` and `fetched_at` the report's own
  (`response_headers` or `stream_event`, and when it arrived), nothing fetched
  (before the first response, source `response_headers` and no `fetched_at`);
  `deepseek` calls `fetch_deepseek_balance` (`/user/balance`); `openrouter`
  calls `fetch_openrouter_key_usage` (`/api/v1/key`, `Prepaid` when
  `limit_remaining` is set, else `Metered`, with remote weekly/monthly USD used
  when larger than the ledger's and `usage_daily` as `today_cost_usd`); either
  without an API key keeps source `http_fetch` with the error
  `USAGE_NO_API_KEY_ERROR`, or with a key and no `base_url`,
  `USAGE_NO_BASE_URL_ERROR`; everything else is `Metered` with source `none`. A
  built-in preset's `console_url` and `usage_route` come from the table behind
  `builtin_provider` (`BuiltinUsageFacts`, read with `builtin_usage_facts` in
  `config/providers.rs`), only for the preset itself, not a `[providers.<name>]`
  entry that replaces it. Fetches run at most `PROVIDER_USAGE_MAX_CONCURRENCY`
  at once under `PROVIDER_USAGE_HTTP_TIMEOUT`.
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
- **OpenCode Go's spent limits** come from `crates/hrdr-llm/src/go_quota.rs`. A
  client whose `base_url` is Go (`is_opencode_go`: the `opencode.ai` host with a
  `go` path segment, which Zen's `/zen/v1` lacks) reads a non-success response
  through `Client::opencode_go_error_from_response`: a 429 whose body is a
  `GoUsageLimitError` naming `metadata.limitName` folds that limit into the
  client's quota slot (`QuotaReport::merge`, so a second spent limit sits beside
  the first). When the limit resets within `MAX_BACKOFF` (a rolling window about
  to roll) the error stays a rate limit the retry loop waits out; further off,
  or with no reset time, it is `ChatErrorKind::UsageLimit`, so the turn stops,
  and its message names the limit and the real wait (`go_limit_message`:
  "OpenCode Go 5 hour usage limit spent; resets in 4h 12m", then OpenCode's own
  `error.message` from the body after " — ") instead of the clamped
  `(retry-after: 60s)`. Any other refusal, and every refusal on any other
  endpoint, is `error_from_response`'s and leaves the slot alone. A successful
  call does not clear the slot: Go serves its free models with a limit spent, so
  a success says nothing about the limit; only its reset time does
  (`QuotaPool::lapsed`). A failed call emits no `AgentEvent::Usage`, so
  `connect_stream` sends `AgentEvent::Quota` with the slot before returning the
  error, and `AgentUsage::record_event` takes it into `AgentUsage::quota` the
  same way; the TUI then puts it on the cached cards (`on_refusal_quota`), so an
  open `/usage` page shows it at once. A sub-agent's refusal is recorded on its
  registry entry without reaching the TUI as an event, so its card catches up at
  the next refresh, while the bar reads the pane at once. `hrdr run --json`
  leaves it out, as it leaves out `Usage`'s `quota`. The mapping is under
  [OpenCode Go](#opencode-go).
- **The TUI** (`crates/hrdr-tui/src/app/commands/usage_view.rs`): `usage_cmd`
  opens the page at once and starts `spawn_provider_usage_refresh`; `r` calls
  `refresh_provider_usage`. `live_oauth_quota` takes `quota` from a
  ChatGPT-OAuth pane, preferring the active pane, then the main pane, then the
  sub-agents in order, and `collect_live_acp_quota` reads each pane's live ACP
  quota handle from its `AgentHandle` without the agent's lock (the first pane
  on a provider keeps it), so a busy pane still contributes its connection. The
  refresh runs the collection on what each ACP connection holds while it asks
  every agent for a fresh snapshot at once (`acp::quota::refresh_acp_quota`),
  then fills their cards with the answers (`apply_acp_refresh`), so it takes one
  timeout however many agents there are. `focused_provider_quota` feeds the
  status-line `quota` map (the focused pane's live `rate_limits`, else the pools
  of its live `quota`, else those of its agent's live ACP snapshot
  (`focused_quota_billing`), else its cached pools; pools become buckets through
  `hrdr_app::quota_from_pools`, a meter keyed by its meter id unless an earlier
  meter took the id, and then by `pool/meter`, and a meter of an unavailable
  pool marked `disabled`), and `focused_provider_usage_badge` the native bar's
  badge (from the focused pane's live `quota`, else its live ACP snapshot, else
  its cached snapshot, else its live `rate_limits`: the tier, the first two
  meters with a share used, and the worst of an exhausted pool, an `exceeded` or
  a `warning` meter, leaving out unavailable pools as hudr hides their buckets).
  hudr labels a bucket it does not know by its key, so a ChatGPT account's
  `codex` and `codex_other` limits, which both have `primary` and `secondary`,
  show as `primary`, `secondary`, `codex_other/primary` and
  `codex_other/secondary`; a report whose meter ids are distinct keeps bare ids.
  hudr orders such buckets by key, not by pool. The page itself is the shared
  report (below); `App::render_usage_page` hands it the panes, the cached cards,
  the glyph mode and the width the modal gives its text (`terminal_width`,
  `PAGE_ROW_COLS` before the first frame measures the terminal). When a refresh
  lands, after the live ACP snapshots are applied, `apply_refusal_quotas` puts
  the newest `too_many_requests` report each provider's panes hold (by
  `received_at`) onto that provider's snapshot through `apply_refusal_quota`: a
  `Metered` card becomes `Subscription` with the report's unlapsed pools, source
  and time, and a card of any other kind is left alone; a card an earlier
  refusal made takes the later one. A main-pane `Quota` event does the same, so
  an open `/usage` page shows a refusal as it arrives. That is how `go`'s card
  shows a spent limit; Zen's never does, as no Zen client fills its slot.
- **The report** is built in `hrdr-agent`
  (`crates/hrdr-agent/src/usage_report.rs`), so the page and the agent's tool
  render one text. `render_usage_page` is the session summary (the panes' own
  figures) followed by `render_provider_cards`, the "Connected providers"
  section. It lists every pool and meter, and gives every card a `remote usage:`
  row from its `source` (`usage_source_line`): the source it reads; for source
  `none`, "not read yet; local ledger only" for an `unread` route, "none
  documented; local ledger only" for `none_documented`, else the neutral "none
  read by hrdr; local ledger only", or for an ACP agent without quota "none;
  tier and ledger only (the agent reports no quota)"; then, once the card's
  remote figures have arrived (`fetched_at`), an `as of:` row with their age;
  then the unread route (with its note) and the `console:` link when the card
  has them, and OpenRouter's `today (UTC):` spend. A share the page has both
  figures for is drawn as a text bar beside its number — a quota meter's used of
  its limit, the main agent's context of its window, its prompt cache's read
  share of the measured prompt (`usage_charts.rs`: block glyphs, `#`/`.` in the
  ASCII glyph mode) — and the number stays printed; a bar is sized from the
  finished row inside the width the page renders at (the modal's content width,
  `PAGE_ROW_COLS` before the first frame measures the terminal, re-rendered when
  the terminal is resized while the page is open), so a row that fills that
  width keeps its figures and drops the bar and no bar wraps mid-bar — the
  tokens row's figures alone run past an 80-column modal, so its prompt-cache
  bar needs a wider terminal. No sparkline or distribution chart is drawn: the
  page's data carries no per-day series and no per-model spend breakdown.
- **The agent** reads the same cards with the read-only `agent_usage` tool,
  registered on every hrdr agent beside `models`. Being read-only, it stays in a
  read-only profile; jail's fixed tool set (`JAIL_TOOLS`) drops it, as does a
  profile `tools:` list that leaves it out, and an ACP agent does not get it (it
  is not in `BRIDGED_HRDR_TOOLS`, like `models`). It never fetches today: it
  reads what the last `/usage` refresh cached, and a turn makes no usage read of
  its own (the decisions below change that for the usage tools). The TUI stores
  each refresh that lands in a `ProviderUsageCache` with the time it was
  collected (`App::publish_provider_usage`); a refusal's limit put on a card
  between refreshes replaces the cards without moving that time
  (`on_refusal_quota`). The cache reaches the agent on
  `AgentConfig::provider_usage_cache`, and sub-agents share it because their
  config is cloned from the parent's. The tool answers with how long ago the
  cards were collected, then `render_provider_cards` with ASCII bars (fewer
  tokens than block glyphs, and the same text whatever the glyph mode): the
  page's own section, row for row, each card's `as of:` row its figures' age and
  an `error:` row a failed read. Before the first refresh, and always in a
  headless `hrdr run`, which collects none, it says nothing has been collected
  and to open `/usage`. The cards hold no key: the collection reads with it and
  hands on only figures and redacted errors.

### Gaps in today's behaviour

- **An ACP turn's cost is counted only when the agent reports one** and the
  provider is `metered`; otherwise its `Usage` event carries no `cost_usd`, so
  the agent's own cost reads as unknown. ACP turns carry no `rate_limits`. The
  ACP reader loop in `acp/mod.rs` handles `session/update`,
  `quota/status_update`, `_auth/status_update` and `auth/status_update` and
  drops every other notification.
- **The ACP tier** is read from `_meta.antigravity.tier` only (`acp_tier()` on
  `SessionNewResult` / `SessionLoadResult`).
- **A refused Codex call reports no quota.** The `x-codex-*` headers are read
  only off a successful response, so while the account is blocked (a 429) the
  card and the bar keep the last successful reading, which can show a window
  short of its limit. Reading the limit off the 429 would be the same capture
  hrdr does for OpenCode Go (`go_quota.rs`).

## Sources by provider

| Provider                          | Billing                                     | Source that exists                                                                                                              | hrdr reads it                                    |
| --------------------------------- | ------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------ |
| `claude` (API key)                | metered                                     | `anthropic-ratelimit-*` headers (API rate limits, not plan windows); an organization usage and cost API that needs an admin key | headers yes; usage API no, card neutral          |
| Claude over ACP (`claude-acp`)    | metered (Enterprise login: subscription)    | `claude-acp` over ACP `quota/status` (below)                                                                                    | yes                                              |
| `openai` (API key)                | metered                                     | no plan windows; an organization usage API that needs an admin key                                                              | ledger only, card neutral                        |
| `openai` on ChatGPT OAuth (Codex) | subscription                                | `x-codex-*` response headers and the `codex.rate_limits` SSE event (below)                                                      | yes                                              |
| `openai` on the ChatGPT plan      | subscription                                | none: no quota header on a response; the account's usage page                                                                   | ledger only; console linked                      |
| `go` (OpenCode Go)                | subscription (5h, weekly, monthly)          | `GET /inference/go/v1/usage` (below); a 429 `GoUsageLimitError`                                                                 | the 429; route not yet, route and console shown  |
| `zen` (OpenCode Zen)              | prepaid credits (console)                   | workspace CSV usage export (below)                                                                                              | not yet; route and console shown                 |
| `command-code`                    | credits, 5h and weekly caps                 | none documented (below)                                                                                                         | ledger only; "none documented", console linked   |
| `xai`                             | metered                                     | not investigated (no usage source in hrdr)                                                                                      | ledger only                                      |
| `deepseek`                        | prepaid                                     | `GET /user/balance`                                                                                                             | yes                                              |
| `openrouter`                      | prepaid or metered                          | `GET /api/v1/key`                                                                                                               | yes, `usage_daily` as today's spend (this key's) |
| `local`                           | none                                        | none                                                                                                                            | ledger only                                      |
| ACP presets and `kind = "acp"`    | per agent (`billing` or detected auth kind) | ACP `usage_update` (context size, cost) and, where the agent advertises it, ACP `quota/status`                                  | context size, cost, tokens and quota             |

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
cookie. The model API offers two more sources: a documented usage route (below),
and a 429 `GoUsageLimitError` carrying `Retry-After` and `metadata.limitName`
when a limit is used up. The usage route is documented (read 2026-12-21 in
`anomalyco/opencode` `services/site/src/docs/content/console/go.mdx` at
`8ae63be1fb`, the live [Go docs](https://opencode.ai/docs/console/go/) § Usage):
`GET https://opencode.ai/inference/go/v1/usage` with the Go API key as a bearer
token returns `usage.rolling` (5h), `usage.weekly` and `usage.monthly`, each
`status` (`ok` or `rate-limited`), `percent` (whole number, 0–100) and
`resetsAt` (ISO 8601); `401` without a valid key, `403` `EntitlementError`
without a Go subscription. The same page names
`https://opencode.ai/inference/go` as the API base, where hrdr's preset uses
`https://opencode.ai/zen/go/v1`; the same route under that base,
`https://opencode.ai/zen/go/v1/usage`, answers `401` `AuthError` without a key
(probed 2026-12-21), so it exists there too. hrdr does not read the route yet
(the owner decided 2026-12-21 that it will:
[decisions](#decisions-owner-2026-12-21)): the card says "not read yet", names
the documented `/inference/go/v1/usage` URL (`usage_route`) and links the
console, where the docs say usage is tracked under **Go subscription**:
`https://opencode.ai/console`.

The 429 is read (`go_quota.rs`): it arrives with the refused call itself, which
is why it stays beside the route. After a refusal the `go` card's source is
`too_many_requests`, so its `remote usage:` row reads "only a limit a 429 named
as used up; local ledger otherwise", while the unread-route note and the console
link stay.

Verified in `anomalyco/opencode`: the gateway's handler
(`packages/console/app/src/routes/zen/util/handler.ts` at `1573a7b608`, the last
version before the Zen routes became a proxy to OpenCode's separate inference
service) throws `GoUsageLimitError` only for a Go (`lite`) subscription, with
the limit names `5 hour`, `weekly` and `monthly` and the seconds until that
window resets, and answers it as

```json
{
  "type": "error",
  "error": { "type": "GoUsageLimitError", "message": "…" },
  "metadata": { "workspace": "wrk_…", "limitName": "5 hour" }
}
```

with status 429 and `Retry-After` set to those seconds. The current tree
(`5806817af7`) pins the same body in `packages/core/test/session-error.test.ts`
and reads `metadata.limitName` in `packages/schema/src/go-refusal.ts`, which
also lets `metadata` carry `reason`, `resumesAt`, `product`, `source`, `action`
and `secondary`; hrdr reads none of those. Free models skip the limit checks, so
a Go call can succeed while a limit is spent.

hrdr's mapping: the named limit is a pool whose id is the name lowercased with
every run of other characters one `_` (`5_hour`), labelled with the name as
sent, `exhausted`, with one meter of the same id and label at `used_pct` 100,
status `exceeded`, and `resets_at` from the `Retry-After` (seconds or an
HTTP-date, unclamped by the `MAX_BACKOFF` retry ceiling; none without one). The
meter's 100% is what puts the limit into the status line's `quota` map, which
takes only meters with a share used, and it is what `exhausted` means. No window
length is set: the refusal does not send one.

### OpenCode Zen

Zen is paid from the console's prepaid credits
([billing docs](https://opencode.ai/docs/console/billing/): "To check your own
spending, open **Usage › My usage**" in the console). No balance route is
documented. A workspace usage export,
`GET https://opencode.ai/console/api/v2/usage/export?range=7d|30d|90d`
([usage export docs](https://opencode.ai/docs/console/api/usage-export/), read
2026-12-21), returns CSV rows per UTC day, member, provider and model; it takes
a console API key (`oc_sk_…`) with **Usage › Read**, which a Full-access or
Read-only key has, held by a workspace owner or admin or a service account (a
member's key gets `403`). hrdr does not read it: the card says "not read yet",
names the route with that key note (`usage_route`) and links
`https://opencode.ai/console`.

### Command Code

Command Code bills monthly credits paced by a 5-hour and a weekly cap
([usage limits docs](https://commandcode.ai/docs/resources/usage-limits), read
2026-12-21). Its own CLI's `/usage` shows those meters through a route Command
Code does not document (`/provider/v1/usage` answers `404`, probed 2026-12-21),
so the card says "none documented" (`usage_route`), shows local ledger totals
only and links the Studio usage page, `https://commandcode.ai/settings/usage`
(billing is `https://commandcode.ai/settings/billing`).

### ACP agents

- **`usage_update`** (ACP Session Context Size and Cost RFD) carries `used`,
  `size` and an optional `cost {amount, currency}`, the cumulative session cost
  including descendant sessions. Which agents send `cost`, checked 2026-12-21 in
  their published npm packages:
  - `claude-agent-acp` 0.118.1 sends it from both cores. The v1 core, which hrdr
    speaks (`ACP_PROTOCOL_VERSION = 1`), sends it on each `result` message
    (`dist/v1/acp-agent.js`:
    `cost: { amount: message.total_cost_usd, currency: "USD" }`, beside
    `session.lastTotalCostUsd`), but only when the turn produced assistant usage
    (`lastAssistantTotalUsage !== null`), so a turn without one reports no cost;
    the v2 core does the same from `src/v2/reports.ts`. A `usage_update` after a
    compaction carries no `cost`.
  - OpenCode 1.19.3 (the `opencode` binary) sends
    `cost: { amount: totalSessionCost, currency: "USD" }`.
  - Command Code (`command-code` 1.100.1, `dist/cli.mjs`) sends
    `cost: { amount: costUsd, currency: "USD" }` when it has a cost.
  - Gemini CLI (`@google/gemini-cli` 0.74.1) sends `usage_update` with `used`
    and `size` only.
  - `agy` 1.6.0 and `codex-acp` 0.16.0 ship as native binaries; their strings
    name `usage_update` but do not show whether they send `cost`. Not
    determined.
- **`token_usage`** is a draft session update (end-turn token usage RFD) that
  would replace the unstable `PromptResponse.usage`. No agent hrdr runs sends
  it: the string is absent from `claude-agent-acp` 0.118.1, Gemini CLI 0.74.1,
  Command Code 1.100.1, OpenCode 1.19.3 and `agy` 1.6.0, and the `token_usage`
  strings in `codex-acp` 0.16.0 are Codex's own turn metrics
  (`codex.turn.token_usage.*`, `total_token_usage`), not an ACP update. hrdr
  does not parse it; its token sources stay `SessionPromptResult.usage` and
  `_meta.antigravity.turnUsage`.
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
    still holds. The slot lives with the connection. The agent publishes its
    tier, connection and cost tracker into a lock-free `AcpQuota` handle on
    `AgentHandle` whenever its ACP session opens or is replaced, and clears it
    on `clear()`, a resume handover, `set_cwd()`, a model switch away from that
    ACP server (to a native provider or another ACP server), a broken transport
    and retirement. `/usage` and the status bar read that handle, so a
    `quota/status_update` arriving mid-turn reaches the bar at once and a busy
    pane still contributes its connection to a `/usage` refresh.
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
- **An agent's auth status can say how it bills.** ACP pool ids are agent-chosen
  and not to be interpreted, so a `plan` pool is no evidence of a subscription;
  the provider's `billing` config key or, when it is unset, the agent's reported
  auth kind says it instead (see [ACP cost and billing](#acp-cost-and-billing)).
  `_auth/status_update` carries `authStatus.kind`; the ACP `auth/status` reply
  and `auth/status_update` notification carry the active account's
  `_meta.claudeCode.kind`.
- Whether `agy`, `gemini-acp`, `codex-acp`, `opencode-acp`, `command-code-acp`
  or `grok-acp` advertise `quota` was not checked. The RFD's own survey lists
  OpenCode as having no structured quota, and its plan names Claude Code, Codex
  and Gemini CLI adapters as the ones to map.

### ACP cost and billing

- **Billing** is `AcpBilling` (`subscription` or `metered`), carried on the
  provider's `AcpServerSpec`, with an `AcpBillingSource` saying where it came
  from. A provider's config sets it with `billing` (source `configured`), which
  always wins. When `billing` is unset, hrdr reads the agent's ACP auth kind
  (source `detected`): `_auth/status_update`'s `authStatus.kind`, or the
  `auth/status` reply / `auth/status_update` notification's active account
  `_meta.claudeCode.kind`. `account` maps to `subscription`; `api_key`,
  `external` and `gateway` map to `metered` (`gateway` → `metered` is a guess,
  not verified against a gateway login); `none` and unknown kinds report no
  billing. The mapping is re-applied on every update. On session connect hrdr
  sends one `auth/status` when `billing` is unset and the agent advertised
  `agentCapabilities.auth.status`; a `-32601` refusal, another error or a
  timeout is treated as no detected kind. There is no environment-variable or
  credential-file heuristic. With nothing detected, it is the preset default
  (source `default`): `AcpBilling::default_for` gives `agy` and `grok-acp`
  `subscription`, `claude-acp`, `opencode-acp` and `command-code-acp` `metered`,
  and `gemini-acp`, `codex-acp` and a custom `kind = "acp"` provider
  `PROVISIONAL_ACP_BILLING`, which is `metered`. That last default is decided
  (owner, 2026-12-21; [decisions](#decisions-owner-2026-12-21)).
- **A preset override.** A `[providers.<name>]` entry under a built-in preset's
  canonical name with no `command`, and no `kind` other than `acp`, is a preset
  override (`ProviderConfig::is_preset_override`): `FileConfig::validate` lets
  it set `billing` and `auth_methods` and nothing else, and
  `resolve_provider_in` and `acp_server_specs_in_path` start from the preset and
  take only those two instead of shadowing it; an override does not make an
  uninstalled preset appear. An entry with `command` still replaces the preset,
  as a custom provider. `ProviderConfig::kind` is an `Option` so an absent
  `kind` can be told from `kind = "openai"`; `ProviderConfig::protocol` is how
  it is read.
- **Deltas.** The ACP session keeps the last cumulative cost per currency
  (`acp::cost::AcpCostTracker`, on `AcpSession`). A new session starts from
  nothing; a loaded or resumed one starts from the totals saved with its binding
  (`PersistedAcpSession::reported_cost`), because an agent may report the whole
  stored session's cost again after a reattach (OpenCode's `totalSessionCost`
  is), and that spend is already in the restored session total. A turn's cost is
  how far each currency's total moved; a total below the last is a restarted
  count and all new. A restarted count that has already passed the last total
  when it first reports reads low: only the part above the old total is charged.
- **Where it goes** (`acp::cost::AcpTurnCost`): each report is charged as it
  arrives. On `metered`, the USD delta joins the shared session counter at once,
  so the session cost and `max_cost` see it, and the turn's USD total is its
  `cost_usd` in its `Usage` event and its ledger entry. A turn that fails (its
  transport closes, or the agent refuses it for a spent quota) still records
  that cost: a ledger entry and a `Usage` event with no tokens. A turn dropped
  mid-prompt (a cancel, `/clear`, a model switch, exit) keeps the charge on the
  session counter and writes the ledger entry as it is dropped; its `Usage`
  event, and with it the agent's own cost, is lost. A metered turn whose agent
  reported no USD cost ran uncounted, so it marks the session total a floor
  (`cost_partial`, `≥ $X`), unless it failed before streaming anything, and
  records `reported_no_cost` on the session so the next preflight knows this
  agent reports none; Gemini CLI never reports one. On `subscription` nothing is
  charged and the cap is neither checked nor enforced. A cost in another
  currency is never summed with USD, on either billing.
- **The cap is enforced on a metered ACP turn before it starts and as its cost
  arrives.** Under `max_cost` on metered billing the preflight runs
  `Agent::budget_cap_check` (an exhausted cap wins, whatever the agent reports)
  and then checks whether the agent is known to report no cost: a built-in
  preset that reports none (`gemini-acp`, `codex-acp`, `agy` —
  `reports_cost: false` on `AcpServerSpec`; a custom provider or a preset
  replaced by a custom `command` is assumed to report one), or a session whose
  earlier metered turn did work without reporting a USD cost
  (`AcpSession::reported_no_cost`). Such an agent is refused with
  `UnpricedBudgetRefusal` unless `allow_unpriced` is set, which lets the turn
  run and emits the once-per-session `acp_budget_unenforceable_notice`. An unset
  `billing` resolves through the agent's auth status first, so a subscription
  detected there is not refused. On `subscription` neither the cap check nor the
  unpriced refusal applies. Once a metered turn is running, each `usage_update`
  cost is charged as it arrives; when the session total reaches `max_cost`, hrdr
  sends `session/cancel` once, keeps the partial streamed assistant output in
  history, settles the cost (ledger entry and `Usage` event) and ends the turn
  with `BudgetCapReached`. A cancelled turn's carried notes stay marked as
  delivered.
- **What each agent's reported cost means** (read 2026-12-21; the sources are
  the versions named under the billing decision):
  - **Claude** (`claude-acp`) reports a USD estimate on every turn, subscription
    turns included. The preset's `metered` default fits the API keys and Console
    logins it is for; an Enterprise login reports the auth kind `account`, which
    makes it `subscription`.
  - **codex-acp, `gemini --acp` and `agy`** report no cost, so their billing
    setting changes nothing they charge, and `reports_cost: false` marks their
    presets as known not to report.
  - **OpenCode's** reported cost is already net of subscriptions (zero for
    subscription-covered models), so `metered` is correct for `opencode-acp`.
  - **Command Code** reports a list-price estimate (`estimateSessionCostUsd`)
    whatever the lane, so `command-code-acp` stays `metered` and `/usage` labels
    its figure a list-price estimate.
  - **The ACP spec's `auth/status`** (the Completed RFD `get-auth-state`)
    deliberately leaves out the credential kind and the plan, leaving them to
    `_meta`, which is why detection reads agent-specific `_meta` fields.
- **On `/usage`** each ACP card shows `billing:` and the live session's
  `agent session cost:` per currency, labelled "API-equivalent, not counted as
  spend" on a subscription and "counted as spend" (or "only USD is counted as
  spend") on metered billing (`format_acp_cost_lines` in
  `crates/hrdr-agent/src/usage_report.rs`). The billing row says
  `billing: subscription` when configured, appends `(detected)` when the auth
  kind set it, and `(default)` when only the preset default applies. Command
  Code's cost row prefixes "list-price estimate, " to the spend label. An agent
  with no quota but a reported cost says so on its `remote usage:` row ("the
  agent's reported cost; tier and ledger otherwise"); with neither, "tier and
  ledger only".

## Decisions (owner, 2026-12-21)

- **One internal model shaped like ACP's pools and meters** for every provider,
  replacing the flat quota windows `ProviderBilling` used to carry. It is a
  superset of every source above, and nothing persists the snapshot, so pre-1.0
  it is a clean break with no back-compat.
- **ChatGPT OAuth reads the passive sources only:** the `x-codex-*` headers and
  the `codex.rate_limits` event. See the declined poll below.
- **OpenCode Go reads its usage route** (revised 2026-12-21; the first decision
  assumed Go had none and labelled it as having no remote usage source):
  `GET https://opencode.ai/zen/go/v1/usage` with the Go API key as a bearer
  token, read as an `HttpFetch` card on `/usage` refresh, showing all three
  windows (5h, weekly, monthly) with their resets. A documented route, read with
  the key hrdr already holds. The 429 `GoUsageLimitError` capture stays, since
  it arrives with the refused call itself. Not built yet.
- **The shipped `claude-acp` preset is for API keys** (revised 2027-01-02; the
  first decision kept Claude Pro/Max use on it): it passes `--hide-claude-auth`,
  so the adapter refuses individual and Team plan logins
  ([providers.md](providers.md#claude-acp-policy)). Claude's plan usage is read
  only over ACP, and hrdr has no native Anthropic subscription sign-in. hrdr's
  only OAuth provider kind is `ResolvedProviderKind::ChatGptOAuth`, and
  subscription access to a vendor's models goes through that vendor's own
  unmodified CLI over ACP, as with Gemini
  ([providers.md](providers.md#gemini-oauth-policy)). The native alternatives —
  `GET api.anthropic.com/api/oauth/usage` and the
  `anthropic-ratelimit-unified-*` headers — exist only for OAuth tokens and are
  undocumented (known from community crates only), while `claude-agent-acp`
  reports the same windows through a documented protocol.
- **ACP agents without the `quota` capability** show their tier and hrdr's local
  ledger only. hrdr never reads a CLI's private files for usage.
- **Refresh is event-driven.** Headers and ACP pushes update the snapshot as
  they arrive; `/usage` fetches live. There is no background timer poll.
- **The usage tools collect on demand** (revised 2026-12-21, for these tools
  only; not built yet). The `usage` tool and `agent_usage {id}` (the renames
  that replace today's `agent_usage`) collect like `/usage` does, but only the
  card for that agent's own provider: a card refreshed within a short freshness
  window is reused, a fetch uses the same per-request timeout, and a failed
  fetch answers with the card's error. So a tool call before the first `/usage`
  refresh, or in a headless `hrdr run`, gets figures rather than "nothing
  collected". Every other path keeps "no fetch inside a turn".
- **An ACP agent's reported cost counts when the agent runs on metered
  billing**, because it is real spend: it goes toward `max_cost`, the session
  cost and the spend ledger. Only a subscription run's figure is
  "API-equivalent", shown separately and not counted.
- **A per-provider config key, `billing = "subscription" | "metered"`, says how
  an ACP provider bills.** `agy` and `grok-acp` default to `subscription`;
  `claude-acp` did too until 2027-01-02, and is `metered` since its preset is
  for API keys. Decided with them: `command-code-acp` and `opencode-acp`
  `metered`, and a non-USD cost shown and never summed with USD; the owner
  confirmed those 2026-12-21.
- **ACP billing defaults** (2026-12-21): `gemini-acp` and `codex-acp` default to
  `metered`, and a custom `kind = "acp"` provider without `billing` counts as
  metered — a wrong `metered` stops a subscription run at the cap, while a wrong
  `subscription` lets real spend skip `max_cost`.
- **When `billing` is unset, hrdr reads it from the agent's reported auth kind**
  (2026-12-21, revised after research the same day; built). The order:
  1. `billing` set in config wins.
  2. Otherwise the agent's ACP auth kind, where it reports one: the
     `_auth/status_update` notification's `authStatus.kind`, or the
     `auth/status` active account's `_meta.claudeCode.kind` (and the ACP
     `auth/status_update` notification's active account). `account` maps to
     `subscription`; `api_key`, `external` and `gateway` map to `metered`
     (`gateway` → `metered` is a guess, not verified against a gateway login).
     It is re-applied on every update. claude-agent-acp
     (`agentclientprotocol/claude-agent-acp` v0.118.1, `src/auth-status.ts`) and
     codex-acp (`agentclientprotocol/codex-acp` v2.16.1,
     `src/AuthStatusMeta.ts`) both report it.
  3. Otherwise the preset default (`AcpBilling::default_for`).

  `/usage` says when billing was detected rather than configured (`(detected)`,
  with `(default)` for the fallback). There is no environment-variable heuristic
  and no reading of credential files: only Claude reliably uses an API key from
  the environment, Codex ignores one unless explicitly authenticated with it,
  and forcing Gemini's key method clears its cached Google login.

- **A metered ACP agent that reports no cost is refused under `max_cost`**
  without `allow_unpriced` (2026-12-21; built), as a native unpriced model is in
  `budget_preflight`: known from the preset (`gemini-acp`, `codex-acp`, `agy`)
  or from an earlier metered turn that did work without a USD cost;
  `allow_unpriced` runs it with a once-per-session notice. A metered turn that
  reaches `max_cost` mid-turn is stopped with `session/cancel`, keeps its
  partial streamed output, settles the cost and ends with `BudgetCapReached`.
  Neither applies on subscription billing.
- **`/usage` rows show no cost when nothing in the session was priced**
  (2026-12-21; not built yet): a local-only session shows no cost anywhere.
  `cost unknown` stays for an unpriced agent beside priced ones.
- **`/status` keeps tokens, cache and context per pane, and cost as the session
  total** (2026-12-21; no change). A session-wide token total would need a
  shared session token counter like the cost one
  (`AgentRegistry::session_spend`), since a sum over registry entries loses
  pruned runs and double-counts restored ones.
- **Session cost display.** The status line, `/session` and `/usage` show the
  session total whatever pane is focused. Per-agent cost comes from a per-agent
  counter kept beside the shared session counter; an ACP turn's per-agent cost
  is shown as unknown, not zero, unless the agent is metered and reported it.
  The fact behind it: every agent in a session charges one shared counter, held
  on `AgentRegistry` (`AgentRegistry::session_spend`) and handed to each
  sub-agent as its `cost_total` (`delegation/worker.rs`), so `max_cost` already
  counts sub-agent spend. The per-agent counter is `AgentUsage::own_cost_usd`
  and `own_cost_partial`.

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
