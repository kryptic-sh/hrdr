# Test-only OAuth token-endpoint override

Raised 2026-10-20 (owner question; from the config-mutation / OAuth questions).

**Open:** the real token exchange (`openai_refresh`, the login code exchange),
the path preference captured at login completion and the credential save after
it have no test; they were checked by reading. Refresh coordination is already
tested through injected closures (`coordinated_access_core`).

**Decided (owner, 2026-12-26):** add a test-only endpoint override, out of reach
of a release build's users.

**What it takes:** the override, and tests of the exchange, the captured
preference and the credential save against a local endpoint.

**Evidence:** `crates/hrdr-agent/src/oauth.rs`.
