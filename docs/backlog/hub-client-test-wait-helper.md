# The hub client's tests repeat one waiting loop

Raised 2026-12-27.

**Open:** the tests in `crates/hrdr-agent/src/hub/client/tests/` poll until the
client is connected, each with a copy of the same loop. One
`wait_until_connected` in `tests/mod.rs` replaces them;
`hub/server/tests/mod.rs` has a private one.
