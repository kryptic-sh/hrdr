# `infr serve` API: context-full end, prompt_cache_key, capabilities, branch testing

Raised 2026-12-26 by the owner: `infr serve` is getting a wider API (its plan
`serve-api`), and hrdr should read it. Four pieces:

- read a run cut off because the context is full apart from one at the output
  limit. infr names it `"context_full": true` on the choice, beside
  `finish_reason: "length"` and absent otherwise (announced 2026-12-26, being
  written). hrdr's `Accumulator::truncated` treats both ends alike today;
- send `prompt_cache_key` to infr once its model card says it reads it;
- read capabilities (tools, image input, `reasoning_effort` values) from the
  model card instead of hard-coding them;
- test hrdr against infr's branch before each of infr's landings.

Announced 2026-12-27 for `/v1/chat/completions`, after infr v0.11.0, and not
tested against hrdr yet:

- `reasoning_effort` takes null, `none`, `minimal`, `low`, `medium`, `high`,
  `xhigh` and `max`, the levels `normalize_effort` sends. A model that doesn't
  reason answers 400 "unsupported parameter: reasoning_effort", which
  `unsupported_param` handles by dropping the field. A level the model refuses
  is a 400 about the value, which must reach the user and not drop the field;
- `chat_template_kwargs.enable_thinking` and `parallel_tool_calls`: hrdr sends
  neither there, and needs neither.

**Evidence:** the owner's plan and infr's announcement, 2026-12-26. Checked in
hrdr's code the same day: a 500 with a fixed text is retried by its status, and
`usage.completion_tokens_details.reasoning_tokens` is already read.
