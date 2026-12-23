# Test-only OAuth token-endpoint override

Raised 2026-10-20 (owner question; from the config-mutation / OAuth questions).

**Open:** the real token exchange (`openai_refresh`, the login code exchange),
the path preference captured at login completion and the credential save after
it have no test; they were checked by reading. Refresh coordination is already
tested through injected closures (`coordinated_access_core`).

**What it takes:** owner choice: add a test-only endpoint override, or accept
the exchange, captured preference and credential save as source-inspected.

**Options:** add a test-only endpoint override, or accept these as
source-inspected.

**Recommendation (not an answer):** add the override — the real token exchange
and the captured preference and credential save have no test, so the override
makes them testable against a controlled endpoint.

**Evidence:** `crates/hrdr-agent/src/oauth.rs`.
