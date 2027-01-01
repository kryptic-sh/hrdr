# Rebirth e2e test fails under thread-parallel `cargo test`

2027-01-01, raised to high priority by the owner 2027-01-02.

**Open:** `cargo test -p hrdr-tui --lib` (plain `cargo test`, tests in threads)
intermittently fails
`app::e2e::rebirth::an_in_flight_rebirth_tool_call_is_settled_and_the_next_turn_repairs_history`
at the continuation-marker resume: usually the assertion fails with
`resume_rebirth_session` returning `Ok(None)` where the test expects the
continuation note (`left: None`), once at the `.unwrap()` on the same call when
it returned `Err` instead (2027-01-01, on the slice-3 branch). The rest of the
suite passes (1092 passed, 1 failed). It passes isolated, serially
(`--test-threads=1`), and under `cargo nextest` (what CI runs); reproduced on
base commit `6cd7a4c`, so it predates the rebirth relaunch.

On 2027-01-02 it is the dominant local-gate flake: nearly every reviewer's plain
`cargo test -p hrdr-tui --lib` on an unrelated slice failed only on this test
(1293, 1296 and 1297 passed with this single failure, on different branches and
on `main`), and the armed `HRDR_LEAK_GUARD=1` workspace run failed the guard's
suite on it three times. Each time it passes alone. It makes every full local
`hrdr-tui` run a retry, and it hides real failures in the summary.

**What it takes:** find why the resumed session loses its `continuation` marker
(or fails to open) when this test runs alongside the other hrdr-tui e2e tests in
one process. The e2e tests share the process-wide data home and `ENV_LOCK`
(`crates/hrdr-tui/src/app/e2e.rs`), whose documented limit is that detached
saves resolve the XDG roots when they run, so a concurrent test's
`isolated_data_home` or env swap may redirect a save or the resume lookup; check
that first, then whether the save the test reads is a stale snapshot from before
`SessionState.continuation` was set. Fix the race (test isolation or save
ordering) rather than widening the assertion. Evidence: the failure message
names `resume_rebirth_session` and `left: None`; the base-commit check ran
`cargo test --manifest-path <copy of 6cd7a4c> --locked -p hrdr-tui --lib rebirth`
with the same failure, and the serial and nextest runs passed.
