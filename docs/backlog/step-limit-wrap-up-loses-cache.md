# The last request at the step limit misses the whole prompt cache

2026-12-26.

**Open:** when a turn reaches `max_steps`, `Agent::run` sends one last request
that asks for a text answer. It sends no tools and rewrites the history without
tool blocks (`RequestHistory::ProtocolFree` in
`crates/hrdr-agent/src/turn_loop.rs`), so the prompt shares no prefix with the
requests before it and the whole context is billed and processed again.

**Evidence:** in that day's `hrdr run` logs, every run that reached the limit
and reported cache figures had 0 cached tokens on this request, over several
models, at 94k to 207k tokens of context; the requests just before it were
almost fully cached.

**What it takes:** keep the tools and the history as they are where the provider
can be told not to call one (`tool_choice: "none"` or its equivalent), and keep
the rewrite only for a backend that needs it. Not checked: which of the
supported providers accept that and keep the cache.
