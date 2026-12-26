# Live-provider smoke tests: image/PDF and head-only summarization left

Raised 2026-08-04; the owner allows a few small paid requests with the saved
keys, after being told the expected cost. DeepSeek's tool-call and image checks
passed on 2026-12-26 (`deepseek-v4-flash`, about $0.01 in all) and are recorded
in [providers.md](../providers.md#live-smoke-test-2026-12-26). Still open:

- one image through the OpenAI ChatGPT login (the saved login was refused with
  401 on 2026-12-26 and needs a new login),
- one image and one PDF on Anthropic,
- one PDF through OpenAI chat-completions to settle whether its `file_data`
  takes the `data:` URL hrdr sends
  ([providers.md](../providers.md#attachments-vendor-doc-audit)),
- the head-only summary measurement on Anthropic.

**Evidence:** `docs/providers.md#live-smoke-test-2026-12-26`.
