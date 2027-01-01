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

## How to solve it

1. **A shared per-provider admission gate in `hrdr-llm`** — the one seam every
   request goes through (main agent, sub-agents, hub clients):
   - a concurrency cap per provider endpoint/key (semaphore);
   - proactive pacing from the provider's own rate-limit headers
     (`x-ratelimit-remaining-requests` / `-tokens`, `retry-after`): slow down or
     queue before the 429, not after;
   - a **shared cool-down**: when any request gets a 429, the gate records
     "provider blocked until T" and every other request waits on that instead of
     each failing on its own; waiting retries get jittered order so they spread
     when the window reopens.
2. **Stagger a fan-out**: when several sub-agents spawn in one tick, start each
   after a small jittered delay (e.g. 0–2 s apart) so their first requests are
   not simultaneous. Cheap and covers today's pattern; a band-aid next to (1),
   not a replacement.
3. **Config knobs** for providers whose headers say nothing (local servers like
   infr): optional per-provider `max_concurrent_requests` and a minimum spacing
   / requests-per-minute, beside the existing provider table.

Tests: the gate caps in-flight requests per provider; a 429 with `Retry-After`
holds every waiting request to that provider until it expires (shared state, not
per request); header-driven pacing queues rather than bursting; the spawn
stagger spreads a multi-spawn batch.
