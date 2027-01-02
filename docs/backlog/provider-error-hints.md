# Provider error hints: a MediaError and a spend limit that do not say what to do

Raised 2026-12-26 (from the live-provider smoke run, hrdr 0.35.0).

**Open:** two small finds:

1. **`MediaError::Unsupported` in `crates/hrdr-llm/src/media.rs` says
   "models.dev lists no "pdf" input modality"** — but models.dev lists it for
   `gpt-5.6-luna`; what lacked the modality in that run was the ChatGPT login's
   own model list. The error should name the source it actually used.
2. **A used-up spend limit prints the provider's raw JSON.** OpenCode Go answers
   429 with `BudgetLimitError`, a link to its controls and `resetsAt`; hrdr
   prints the whole body and `hrdr run` exits 5. It should say that the
   account's spend limit is used up, until when, and that a free model of the
   same provider may still work. No retry can help before `resetsAt`.

**What it takes:** two error-message changes plus tests that pin the wording:
the modality-source name in `MediaError::Unsupported`'s `Display`, and reading
`BudgetLimitError` beside `GoUsageLimitError`, the only 429 body
`crates/hrdr-llm/src/go_quota.rs` recognises.

**Evidence:** `media.rs` `Unsupported` message (checked on the tree).
