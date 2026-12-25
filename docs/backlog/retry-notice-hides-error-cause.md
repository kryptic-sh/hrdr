# Retry notice labels every retryable failure a "network error"

2026-12-25

In `crates/hrdr-agent/src/turn_loop/request.rs`, the `RetryBudget::retry`
callback always emits `network error — retrying in <delay> (attempt N/M)`
regardless of what `ChatError` triggered the retry.

When a provider returns an HTTP 429 with `Retry-After: 60` (observed across all
`zen://*-free` models on OpenCode Zen) or a 5xx response, the user and `--json`
callers see `network error — retrying in 60s (attempt 2/10)` with no HTTP status
code, rate-limit indication, or server error message — making a rate limit look
like a connectivity drop.

**What it takes:** format the retry notice from the `ChatError` variant (e.g.,
rate-limit / HTTP status vs. transport error) and include a short cause summary
in both the notice text and structured `--json` notice events.
