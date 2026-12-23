# One shared env lock for tests; hold the guard in the last-model test

Raised 2026-12-21.

**Open:** `hrdr-agent` tests serialise env mutation on several separate locks:
`config::ENV_LOCK` (`config/mod.rs`), `HRDR_MODEL_ENV_LOCK` (`config/tests.rs`,
`auto_compact_size_tests`), module-local `ENV_LOCK`s in `trust.rs`, `skills.rs`
and `session/tests.rs`, and `hrdr_test_support::with_test_env`'s own lock are
separate, so tests on different locks can interleave on shared variables.

Also `a_test_that_asks_for_nothing_still_cannot_write_the_real_last_model_store`
takes no lock by design and resolves `last_model.json` twice (inside
`record_last_model`, then `last_model_path`) through the process-wide
`XDG_DATA_HOME`, which a `with_test_env` test in the same binary may swap
between the two. Decided 2026-12-23: have it hold the public guard over
`with_test_env`'s lock (weakening its "asks for nothing" claim), and add that
guard in `hrdr-test-support` so the other env-lock tests can share it.

**What it takes:** one public guard in `hrdr-test-support` over
`with_test_env`'s lock (the only lock every crate can share), used by the
last-model test and every env-mutating test; detail in
`docs/testing.md#unlocked-siblings-and-with_test_env`.

**Evidence:** `crates/hrdr-agent/src/config/mod.rs`, `config/tests.rs`,
`trust.rs`, `skills.rs`, `session/tests.rs`, `crates/hrdr-test-support`.
