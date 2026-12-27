# One shared env lock for tests

Raised 2026-12-21.

**Open:** `hrdr-agent` tests serialise env mutation on several separate locks:
`config::ENV_LOCK` (`config/mod.rs`), `HRDR_MODEL_ENV_LOCK` (`config/tests.rs`,
`auto_compact_size_tests`), a module-local `ENV_LOCK` in `skills.rs`, and
`hrdr_test_support::with_test_env`'s own lock are separate, so tests on
different locks can interleave on shared variables. `hrdr-app` has more in
`config.rs` and `tests/watch_debounce.rs`, and `hrdr-tui` one in `app/e2e.rs`.

**What it takes:** every env-mutating test takes `with_test_env`'s lock, the
only one every crate can share, through `hrdr_test_support::hold_test_env`;
detail in `docs/testing.md#unlocked-siblings-and-with_test_env`.

**Evidence:** `crates/hrdr-agent/src/config/mod.rs`, `config/tests.rs`,
`skills.rs`, `crates/hrdr-app/src/config.rs`, `crates/hrdr-test-support`.
