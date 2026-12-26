# Provider error hints: the expired login says only 401, and a MediaError names the wrong source

Raised 2026-12-26 (from the live-provider smoke run, hrdr 0.35.0).

**Open:** two small finds:

1. **With a ChatGPT login that expired and could not be renewed, `hrdr run` says
   only `chat endpoint returned 401 Unauthorized: {"detail":"Unauthorized"}`.**
   It should say that the login expired and name `hrdr /login`, and say when a
   renewal failed. Check first what the refresh path reports
   (`crates/hrdr-agent/src/oauth.rs`, `apps/hrdr/src/chatgpt_login.rs`) so the
   message distinguishes "refresh attempted and failed" from "no refresh
   possible".
2. **`MediaError::Unsupported` in `crates/hrdr-llm/src/media.rs` says
   "models.dev lists no "pdf" input modality"** — but models.dev lists it for
   `gpt-5.6-luna`; what lacked the modality in that run was the ChatGPT login's
   own model list. The error should name the source it actually used.

**What it takes:** two error-message changes plus tests that pin the wording:
the refresh-outcome report in the 401 path, and the modality-source name in
`MediaError::Unsupported`'s `Display`.

**Evidence:** the 401 text as run on 2026-12-26; `media.rs` `Unsupported`
message (checked on the tree).
