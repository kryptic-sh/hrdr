# Live-provider smoke tests: DeepSeek, images/PDF, head-only summarization

Raised 2026-08-04; needs the owner's keys and live endpoints.

**Open:** three live checks never runnable in the automated suite:

- DeepSeek built-in provider: run the provider plan's slice 7 (single-turn +
  agentic tool-call turn) against the real API with `DEEPSEEK_API_KEY`; every
  other slice shipped.
- Image/PDF attachments: run a manual smoke with your keys — one image to
  OpenAI, Anthropic and Codex, plus one PDF through OpenAI chat-completions to
  settle whether its `file_data` takes the `data:` URL hrdr sends
  (`docs/providers.md#attachments-vendor-doc-audit`); or accept the docs-pinned
  shapes.
- Head-only summarization request: spend a live-key measurement against
  Anthropic comparing cached tokens for whole-history vs head-only
  summarization, and switch to head-only if it still hits the cache
  (`docs/compaction.md#whole-history-summarization-request`).

**What it takes:** owner runs them with real keys, or accepts the docs-pinned
coverage and records that choice.

**Options:** run each check with real keys (DeepSeek, image/PDF attachments,
head-only summarization), or accept the docs-pinned coverage for it.

**Recommendation (not an answer):** run the DeepSeek and image/PDF checks and
the head-only measurement — each needs live keys and cannot run in the automated
suite, so they are the only evidence the docs cannot supply.
