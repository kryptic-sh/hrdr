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
   reset time); otherwise label it "no remote usage source".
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

The tier-1 cost slice ([backlog](../backlog.md) entry "Session cost reads the
focused pane, and a sub-agent's own cost is the session's total"): the status
line and `/session` show the session total whatever pane is focused, and
per-agent cost comes from a per-agent counter beside the shared one, with ACP
turns unknown per agent. It is planned and implemented there, not here; S5 and
S9 build on its per-agent counter.

## Current state, in brief

Verified 2026-12-21; detail in [usage.md](../usage.md#how-usage-is-fed-today).

- `ProviderBilling::Subscription` carries flat `QuotaWindow`s (`label`,
  `used_pct`, `resets_at`); `ProviderBilling::Acp` carries only a tier.
- The ChatGPT OAuth card never has windows: `codex.rs` fills no `rate_limits`
  and drops unknown SSE events. The 0.29.0 changelog's "OAuth rate-limit
  windows" is therefore not delivered.
- ACP turns send `cost_usd: None` and `rate_limits: None`;
  `SessionUpdate::UsageUpdate` ignores `cost`; the reader loop in `acp/mod.rs`
  drops every notification but `session/update`; `initialize` ignores agent
  capabilities beyond the helpers it already reads.
- `go`, `zen` and `command-code` render as `Metered` with ledger totals and no
  word that no remote source exists. OpenRouter's `usage_daily` is fetched and
  not shown.
- hudr is `0.4.2` in `crates/hrdr-tui/Cargo.toml` (`0.4.3` resolved in
  `Cargo.lock`); 0.5.0 is listed on crates.io (`cargo search`), but its contents
  and API are not verified.

## Slices

Each slice is one coder/reviewer slice, testable offline. Order: S0, S1, S2, S4,
S5, S7, S6, S8, S9. (S3, the `wham/usage` poll, is declined — decision 2; S10,
hub carriage, lives in [plan 21](21-hub-tui-parity.md).)

### S0 — Docs own the usage topic

- `docs/usage.md` owns usage sources, the provider facts, the decisions and the
  declined sources; `providers.md` § Usage sources points at it; plan 05's
  Codex-headers claim is corrected; this plan and its index line exist; the
  backlog's usage entries point at their slices.
- Test: none (docs); `prettier --check` on the touched files.
- Done when: the above lands and every usage-related backlog entry is either a
  pointer to a slice here or listed as out of scope in the coverage table below.

### S1 — Pools and meters as the internal model

- Replace `QuotaWindow` and the windows inside `ProviderBilling::Subscription` /
  `ProviderBilling::Acp` with ACP-shaped
  `QuotaPool { id, label, description, url, state, meters }` and
  `QuotaMeter { id, label, used_pct, used, limit, remaining, unit, window_secs, resets_at, status }`
  (`state` and `status` as enums with an unknown arm treated as the spec says:
  unknown state is `unavailable`, unknown status is neutral).
- Add the snapshot's `source` (response headers, stream event, ACP, 429, HTTP
  fetch, none) and keep `fetched_at` so every consumer can show staleness.
- Update `quota_windows_from_rate_limits` (Anthropic API buckets become one pool
  of meters), `render_usage_page`, `focused_provider_usage_badge` (the first two
  meters, as its `take(2)` does today, plus the worst status; `/usage` shows
  all) and `focused_provider_quota`.
- Clean break: the snapshot is not persisted and the ledger format does not
  change.
- Test: serde round-trip of a snapshot with several pools; TUI e2e render (the
  existing `app/e2e.rs` `TurnMsg::ProviderUsageRefreshed` pattern) with ASCII
  and Unicode bars, several pools, an `exhausted` pool and an unknown status.
- Done when: no `QuotaWindow` remains, `/usage` and the bar render pools and
  meters, and the existing `/usage` tests pass on the new type.

### S2 — ChatGPT OAuth live windows

- In `hrdr-llm`, parse the `x-codex-*` header families (default `codex` and
  every `x-<limit_id>-*` family, credits, limit name) on each Codex response,
  and the `codex.rate_limits` SSE event in `map_event`, into a provider-neutral
  quota report on the client's slot (beside or replacing `RateLimits`).
- Carry it through `AgentEvent::Usage` and `AgentUsage`; map it in
  `collect_connected_provider_usage`: each limit family is a pool, primary and
  secondary windows are meters (`window_minutes` to `window_secs`), credits a
  balance meter, `plan_type` the tier.
- Test: header fixtures for one and several families, a zero/absent window and
  credits; an SSE fixture through the existing `codex_stream` mock-server helper
  in `codex.rs`; and rewrite
  `collect_connected_provider_usage_combines_oauth_prepaid_acp_and_ledger` (or
  add a sibling) so the OAuth windows come from a parsed Codex response, not a
  hand-built `RateLimits`.
- Done when: a mocked Codex stream with these headers and the event yields
  meters on the `openai` OAuth card and in the status-line `quota` map.

### S4 — ACP quota client

- Parse `quota` from the agent's `initialize` capabilities.
- `AcpClient::quota_status()` (only when advertised), called after `initialize`
  and on a `/usage` refresh, bounded by a timeout.
- Route the `quota/status_update` notification in the reader loop to a
  per-connection snapshot slot (full replacement each time).
- Map error `-32003` (`QuotaExceededErrorData`) into a turn error that names the
  pool, the meter and the reset time.
- `Agent::acp_quota()` replaces `collect_live_acp_tiers` as the TUI's source;
  the tier stays as a fallback when no quota is advertised (decision 5).
- Test: the in-memory ACP peer the `acp/mod.rs` tests already drive over
  `tokio::io::duplex` for the client, and the agent-level tests in
  `crates/hrdr-agent/tests/acp_agent_turn.rs` that install a fake client with
  `Agent::set_acp_client`: capability absent (no call made), present, a
  `quota/status_update` arriving mid-turn, and a `-32003` reply. Payloads from
  the RFD's examples.
- Done when: a fake agent's pools and meters appear on its `/usage` card and in
  the status bar, an agent without `quota` gets no `quota/status` request, and a
  `-32003` turn error names its pool and reset.

### S5 — ACP cost and token usage

- Parse `usage_update.cost {amount, currency}`. It is cumulative, so take
  deltas, and reset on a new or loaded session.
- Add the `billing` config key (decision 8): `"subscription" | "metered"` on ACP
  presets and custom `kind = "acp"` providers (`[providers.<name>]`).
  `claude-acp` defaults to `subscription`, and so does `grok-acp` when its
  preset lands.
- **Plan choice, which the owner can override:** the other presets' defaults.
  `agy` defaults to `subscription` (its usual login is a Google AI plan);
  `command-code-acp` and `opencode-acp` to `metered` (Command Code bills
  credits; OpenCode's backends are mostly paid per use, though a Go subscription
  also runs through it, so a Go user sets `subscription`).
- **Setting `billing` on a built-in preset is a partial override** (chosen
  because it is small). A `[providers.<name>]` entry replaces a built-in preset
  entirely today, so changing one key would mean restating the whole provider. A
  `billing`-only entry cannot be written today at all: `FileConfig::validate`
  refuses `kind = "acp"` without a `command`; with no `kind` the entry defaults
  to `ProviderProtocol::Openai` and is refused for an empty `base_url`; and even
  unvalidated, `acp_server_specs_in_path` inserts the name into `shadowed`
  before it checks the command, so the preset would be hidden. S5 needs:
  1. **Validation:** in `FileConfig::validate`, an entry whose canonical name
     (`ProviderName`) is a built-in ACP preset (`builtin_acp_presets`) and that
     sets no `command` is a preset override: it may set `billing` and nothing
     else. Every other entry is validated as today.
  2. **No `kind` needed (recommended).** A preset override is written as just
     `[providers.claude-acp] billing = "metered"`. The code makes this a little
     more than a validation rule: `ProviderConfig::kind` is `#[serde(default)]`,
     so an absent `kind` reads as `Openai` and cannot be told from an explicit
     `kind = "openai"`. S5 makes it `Option<ProviderProtocol>` (absent means
     `openai` for any other name) and updates every reader of `ProviderProtocol`
     (in `hrdr-agent`, `hrdr-app` and `hrdr-tui`). An override that also says
     `kind = "acp"` is accepted; `kind = "openai"` on a preset name without
     `base_url` is still refused.
  3. **Merge instead of shadow:** `acp_server_specs_in_path` and
     `resolve_provider_in` (through `builtin_provider`) start from the preset's
     spec for an override entry and take only `billing` from it, instead of
     shadowing the preset. An entry that sets `command` still replaces the
     preset, as today.

  Tests: `FileConfig::validate` accepts a `billing`-only entry under a preset
  name (with and without `kind = "acp"`) and still refuses the same entry under
  a non-preset name; a `billing`-only `claude-acp` entry keeps the preset's
  command in both `acp_server_specs_in_path` and `resolve_provider_in` and flips
  its billing; an entry with `command` still shadows the preset.

- Per decision 7, the cost's destination follows the billing kind:
  - **`metered`:** the delta feeds the session's shared cost counter (so
    `max_cost` and the session cost) and the ledger's `cost_usd`, like any
    priced call.
  - **`subscription`:** shown as "API-equivalent", apart from the session spend;
    it feeds none of them.
- **Open questions for the owner**, not decided here. For each, a wrong
  `subscription` lets real API-key spend skip `max_cost`, the session cost and
  the ledger; a wrong `metered` stops a subscription run at the `max_cost` cap
  and books API-equivalent figures as spend.
  - `gemini-acp` and `codex-acp` run on either an API key or a subscription
    login. Their default: `metered` (the cap is safe, subscription users set the
    key), `subscription` (subscription users need nothing, API-key users must
    remember the key), or no default (the key is required).
  - A custom ACP provider without the `billing` key: count its cost as metered,
    do not count it, or require the key and refuse the provider's config without
    it.
- **Plan choice, which the owner can override:** a non-USD currency is shown and
  never summed with USD.
- Parse the draft `token_usage` session update only if S5 finds an agent hrdr
  runs that sends it (none was verified); otherwise leave it out and say so in
  `usage.md`. `SessionPromptResult.usage` and `_meta.antigravity.turnUsage` stay
  the token sources.
- Check first whether `claude-agent-acp`'s v1 core sends `cost` (only its v2
  core was verified); if not, record that in `usage.md` and the slice still
  ships the parser.
- Test: fake ACP peer sequences: cumulative to delta, a currency change, a reset
  on a new session (and `token_usage` beside `PromptResponse.usage` if it
  ships); config tests for the `billing` key and each preset's default; and one
  turn test per billing kind, asserting the session cost, the `max_cost` check
  and the ledger's `cost_usd` move for `metered` and do not move for
  `subscription`.
- Done when: `billing` is a config key with preset defaults, a `billing`-only
  entry overrides a built-in preset's billing, an ACP card shows its cost
  labelled by billing kind, `metered` costs reach the session cost, `max_cost`
  and the ledger, `subscription` costs reach none of them (all asserted), and
  the open questions above are decided or still listed here.

### S7 — Honest labels where no source exists

- `go` (until S6), `zen` and `command-code` say "no remote usage source" with
  their console URL, instead of a silent `Metered`; ACP agents without `quota`
  say tier and ledger only.
- Show OpenRouter's `usage_daily`.
- Test: render unit tests for each label and the OpenRouter daily figure.
- Done when: no card renders as bare `Metered` without saying whether a remote
  source exists.

### S6 — OpenCode Go 429 capture

- On a 429 from `go` whose body is `GoUsageLimitError`, record the limit named
  by `metadata.limitName` as an `exhausted` pool with `resets_at` from
  `Retry-After`, on the `go` snapshot only (`go` stays distinct from `zen`
  despite the shared `opencode` auth store). The label from S7 stays for the
  windows that are not exhausted.
- Test: a mock 429 response through the client error path, plus an unrelated 429
  that must not mark a limit.
- Done when: a `GoUsageLimitError` 429 shows the named limit as exhausted with
  its reset on `/usage` and in the bar, and clears after the reset time.

### S8 — hudr 0.5 quota gauge

- Update `hudr` to 0.5 with `cargo update` / `cargo add`, expose its quota gauge
  through hrdr's `[hudr]` table, and feed pools and meters into the status-line
  `quota` payload.
- hudr 0.5's API (`hudr::config::QuotaGauge::{Remaining, Used}`,
  `[segments.quota] gauge = "used"`, settable through `Config::apply_value`) is
  as the backlog recorded it and not yet read against the published crate; read
  the installed 0.5 source before coding. The payload key shape for several
  pools (for example `pool/meter`) waits on that read.
- Test: `hudr_status.rs` and `hrdr-app/src/statusline.rs` payload tests with
  several pools and a gauge override.
- Done when: hudr 0.5 resolves, the bar shows the focused provider's meters with
  the configured gauge, and the payload tests pin the key shape.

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

| Backlog entry or plan item                                                                                                              | Covered by                                                                                                      |
| --------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| "OpenCode Go usage limits are missing from `/usage`"                                                                                    | S6, with S7's label until then                                                                                  |
| "`agent_usage` tool: expose `/usage` data to the orchestrator/main agent"                                                               | S9                                                                                                              |
| "Command Code cache-auto and usage gaps", usage half                                                                                    | S7                                                                                                              |
| Same entry, cache-auto half                                                                                                             | Out of scope: prompt-cache detection, not usage; stays in the backlog                                           |
| "Update hudr dependency and integrate hudr's new status-bar feature after its release"                                                  | S8                                                                                                              |
| Tier-3 lines "`agent_usage` tool; OpenCode Go usage limits and Command Code … usage in `/usage`" and "hudr 0.5 quota gauge integration" | S9, S6, S7, S8; moved into the "Between tiers 1 and 2" block                                                    |
| "OpenAI OAuth usage-dashboard parity" (Older open items, and its Questions-for-the-owner index line)                                    | Out of scope: how hrdr's traffic appears in OpenAI's dashboard, not usage hrdr shows; blocked on a subscription |
| "hudr status-line leftovers": flat keys, `wrap` layout, hudr config refresh                                                             | Out of scope: status-row rendering, not usage data                                                              |
| "hudr status-line leftovers": the timeout does not kill what the shell started                                                          | Out of scope: tier 1 "Smaller defects"                                                                          |
| "Session cost is not in durable transcript metadata"                                                                                    | Out of scope: tier 1 "Session cost"                                                                             |
| "Session cost reads the focused pane, and a sub-agent's own cost is the session's total"                                                | Out of scope: tier 1 "Session cost"; it is this plan's prerequisite                                             |
| "TUI hub forwarding drops event kinds and sub-agent events" (`Usage` drops cache, reasoning, `cost_partial`, `rate_limits`)             | [Plan 21](21-hub-tui-parity.md) Slice 3 (tier 2), carrying S1's snapshot type rather than `RateLimits`          |
| Plan 21 remote `/usage`                                                                                                                 | Plan 21 Slice 12, reusing S9's report                                                                           |
| Plan 05's false Codex-headers claim                                                                                                     | S0 (corrected in place; the plan's deletion is tier 2 item 13)                                                  |
| Plan 05 order-of-work item 5, "provider quota/rate-limit fields, per provider"                                                          | S2 (Codex), S4 (ACP agents)                                                                                     |
| Plan 14's unmet promises (deleted plan): Claude/Codex OAuth windows                                                                     | S2 (Codex); S4 (Claude, through `claude-acp`, decision 4)                                                       |
| Plan 14's unmet promise: map ACP `usage_update` / `AcpUsage` into the snapshot                                                          | S5                                                                                                              |
| "Grok (xAI) provider and CLI support", `grok-acp` subscription usage                                                                    | S4 covers it once the preset exists, if `grok-acp` advertises `quota` (not checked); the preset stays tier 3    |
| `providers.md` § Usage sources                                                                                                          | S0 (moved to `usage.md`)                                                                                        |
