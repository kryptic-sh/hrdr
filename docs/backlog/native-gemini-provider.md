# Native `gemini://` API-key provider

Raised 2026-12-18 (decided).

**Open:** build Path A: a native `gemini://` provider for direct Google AI
Studio API keys with `crates/hrdr-llm/src/gemini.rs` (not yet in the tree) —
SSE, `thoughtSignature`, effort→`thinkingConfig` and `inlineData`. Policy is in
`docs/providers.md#gemini-oauth-policy`; never reuse consumer OAuth.

**What it takes:** the provider module, catalog/window handling, usage/modality
mapping and tests.

**Evidence:** no `gemini` in `BUILTIN_PROVIDERS` and no
`hrdr-llm/src/gemini.rs`; only the `gemini-acp` preset exists.
