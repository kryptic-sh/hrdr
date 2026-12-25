# Provider TTFB and idle-stream timeout on stalled API calls

2026-12-26.

Observed repeatedly during headless
`hrdr run --trust --agent reviewer --model go://deepseek-v4.1-flash --max-steps 12`:
when the tool-round limit is reached and `hrdr` prints
`[tool-round limit reached (12) — asking the model to wrap up]`, the final
completion request can hang silently for >3 minutes with zero bytes returned
from the upstream stream until externally cancelled.

- Add configurable TTFB (time-to-first-byte / response-headers) and per-chunk
  idle-stream timeouts on provider HTTP/SSE calls so a stalled upstream stream
  does not hang headless or TUI runs indefinitely.
- Retry cleanly (with backoff, respecting cancellation) or surface a clear
  timeout error to the caller when the upstream stops responding.
- Also check whether the wrap-up request sent after hitting `--max-steps` (e.g.
  omitting or emptying `tools` on `--agent reviewer`) triggers a specific stall
  on `go://deepseek-v4.1-flash`.
