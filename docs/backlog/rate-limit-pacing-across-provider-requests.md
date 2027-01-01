# Rate limits hit by bursts of parallel sub-agent requests

2027-01-01

Owner report (batch fan-out of 5 sub-agents on `go://deepseek-v4.1-flash`): one
sub-agent got `rate limited (HTTP 429) — retrying in 31s (attempt 2/10)`.

Today the requests of the main agent and every sub-agent go straight at the
provider; each request retries on its own:

- `RetryBudget` (`crates/hrdr-llm/src/retry.rs`) retries a 429 with jittered
  backoff, honouring `Retry-After` — but per request, so five agents that spawn
  together each discover the 429 themselves and re-collide on the retry.
- Sub-agent concurrency caps (`SubagentSlots`,
  `crates/hrdr-agent/src/delegation/slots.rs`) bound concurrent sub-agents per
  capability and writer-per-tree, are optional (unlimited unless configured),
  and know nothing about the provider.

Approved by the owner (2027-01-01): go with the design below.

## How to solve it

**Per provider — never one global limit.** Each provider (by name, and its
endpoint/key) has its own gate state and its own policy, because only some
providers rate-limit at all: a local service (a local llama.cpp / infr endpoint,
Ollama, a self-hosted gateway) has no rate limit and must not be throttled,
while a hosted provider enforces its own requests/tokens window.

1. **A shared per-provider admission gate in `hrdr-llm`** — the one seam every
   request goes through (main agent, sub-agents, hub clients), keyed by
   provider:
   - a concurrency cap per provider (semaphore), off by default for a provider
     with no rate limit (local);
   - proactive pacing from the provider's own rate-limit headers
     (`x-ratelimit-remaining-requests` / `-tokens`, `retry-after`): slow down or
     queue before the 429, not after. Only the provider whose response carried
     them is paced; a local provider is never throttled by them.
   - a **shared cool-down** per provider: when any request to that provider gets
     a 429, the gate records "this provider is blocked until T" and every other
     request to it waits on that instead of each failing on its own; waiting
     retries get jittered order so they spread when the window reopens. Other
     providers are unaffected.
2. **Stagger a fan-out**: when several sub-agents spawn in one tick, start each
   after a small jittered delay (e.g. 0–2 s apart) so their first requests are
   not simultaneous — and only for providers that have a limit (a batch of
   local-model sub-agents needs no stagger). Cheap and covers today's pattern; a
   band-aid next to (1), not a replacement.
3. **Config knobs, per provider**, for providers whose headers say nothing or
   lie (local servers like infr have none): optional `max_concurrent_requests`
   and a minimum spacing / requests-per-minute beside the existing provider
   table; a provider with none set and no rate-limit headers is unlimited (a
   local service stays unlimited).

Tests: the gate caps in-flight requests per provider and leaves a local
(headerless, uncapped) provider unthrottled; a 429 with `Retry-After` holds
every waiting request to that provider until it expires (shared state, not per
request) and does not touch another provider's requests; header-driven pacing
queues rather than bursting; the spawn stagger spreads a multi-spawn batch (and
skips it for an unlimited provider).
