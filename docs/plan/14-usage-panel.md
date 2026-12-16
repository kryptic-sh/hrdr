# 14 — Unified `/usage` panel & per-agent provider usage

Status: **planned** (recorded 2026-12-16). Builds on `hrdr`'s existing session
cost tracking, status-line `QuotaSnapshot`, and
[13 — ACP providers & models in `hrdr`](13-acp-providers.md).

## Goal

Give the user one central `/usage` TUI page (primary command, keeping `/cost` as
an alias) showing live usage, balances, and quota limits across **every
connected provider** — whether subscription-based, credit-balance API, metered
API, or ACP — while making the status bar follow the **currently focused
agent's** provider (main agent vs delegated sub-agent).

## Provider-agnostic usage model

Introduce a single provider-agnostic `ProviderUsageSnapshot` (in `hrdr-llm` /
`hrdr-agent`) that every provider backend — OAuth, API key, and ACP — populates
with whichever billing/quota shape applies:

1. **Subscription / rolling-window quotas** (e.g. Claude / Codex OAuth, ACP
   subscription tiers where exposed):
   - Rendered with **progress bars** per window (e.g. 5-hour window, weekly
     window), percentage used, and reset countdown, plus plan/tier name.
2. **Prepaid / credit-balance APIs** (e.g. DeepSeek `GET /user/balance`,
   OpenRouter credits):
   - Rendered with **remaining account balance** (currency + amount, granted vs
     topped-up where reported) and last-refreshed timestamp, alongside current
     session spend.
3. **Metered / unlimited APIs** (e.g. OpenAI, Anthropic, or custom API-key
   providers without a balance endpoint):
   - Rendered with **this week's** and **this month's** aggregated spend (USD)
     and token totals (input, output, cache read/write, reasoning), computed
     from `hrdr`'s local persisted session usage/cost ledger.

Every snapshot also carries the active session's live token/context metrics
(`ctx_used`, `context_window`, `input_tokens`, `output_tokens`,
`cache_read_tokens`, `reasoning_tokens`) so API, OAuth, and ACP sessions all
feed the same status bar and `hudr` JSON shape.

## Per-focused-agent status bar

- When the user focuses the **main agent** (for example, Claude via API key or
  OAuth), the status bar displays that agent's provider usage/limits and context
  window.
- When the user focuses a **sub-agent** (for example, Gemini 4 Neon via
  `agy acp` or a different API provider), the status bar switches to that
  sub-agent's provider usage/limits and context window.

## `/usage` TUI page (with `/cost` alias)

- Primary slash command: **`/usage`**; **`/cost`** remains registered as an
  alias opening the same page (explicit exception to pre-1.0 rename removal).
- Layout:
  - **Current session summary:** focused agent + all active sub-agents' token
    counts, cache hit rate, context fill, and session cost.
  - **Connected providers list:** one card/section per connected provider
    (subscription progress bars for OAuth/quota providers, remaining balance for
    prepaid APIs like DeepSeek, weekly + monthly spend/tokens for metered APIs,
    and tier + turn usage for ACP providers).
  - Non-blocking background refresh with staleness indicator and manual refresh
    key (`r`), never blocking the TUI or leaking API keys.

## Phased plan

1. **Provider-agnostic `ProviderUsageSnapshot` & local weekly/monthly ledger.**
   Define the unified usage/quota/balance struct and aggregate weekly/monthly
   per-provider spend + token totals from persisted session transcripts/state.
2. **Provider balance & quota fetchers.** Wire existing OAuth quota fetchers,
   add prepaid balance fetchers (starting with DeepSeek balance and OpenRouter
   credits), and map ACP `usage_update` / `AcpUsage` + tier metadata into the
   same snapshot.
3. **Per-focused-agent status bar & `/usage` TUI page.** Switch status bar
   metrics to follow the focused agent's provider, promote `/cost` to `/usage`
   (keeping `/cost` as an alias), and render progress bars, balances, and
   weekly/monthly API totals cleanly (with ASCII-mode fallback).
