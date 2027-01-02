# Test-only OpenRouter token-endpoint override

Raised 2026-10-20 (owner question; from the config-mutation / OAuth questions).

**Open:** `openrouter_exchange` posts to a fixed URL, so the login's code
exchange and the credential save after it have no test; they were checked by
reading.

**Decided (owner, 2026-12-26):** add a test-only endpoint override, out of reach
of a release build's users.

**What it takes:** the override, and tests of the exchange and the credential
save against a local endpoint.

**Evidence:** `crates/hrdr-agent/src/oauth.rs`, `openrouter_exchange_and_save`
in `crates/hrdr-app/src/login.rs`.
