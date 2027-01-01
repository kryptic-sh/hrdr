# Unattributed flakes: tool round, nextest shell/watch, native pipe, messaging/IPC, PowerShell timeout, config mutation

Raised 2026-10-09.

**Open:** eight unattributed or unreproduced flakes, and one theoretical:

- `a_real_tool_round_keeps_the_scrolled_up_viewport` failed once with
  `Elapsed(())` and leaked tempdirs into `/tmp`; never attributed.
- Default-nextest shell/watch timeouts during session-write label work
  unattributed; reduced-concurrency runs passed unchanged.
- Native-pipe backpressure tests intermittently fail:
  `backpressure_write_timeout_releases_native_handle` /
  `dropped_backpressured_write_releases_native_handle` (`transport_windows.rs`);
  uncorrected; root-cause the intermittent Windows failures.
- Unattributed messaging and IPC flakes: one full-suite run saw
  `Messaging::start` fail with `WouldBlock` (old 2 s wire retry; directory ops
  now `DIRECTORY_DEADLINE`); one later run passed. Session-save timing failures
  unattributed. One parallel `local_ipc` run failed
  `native_cross_process_rejects_malformed_truncated_and_stalled_frames` after a
  43 s stall (four reruns ~5 s); a 2026-10-18 Windows run failed it and
  `native_cross_process_sequential_clients` on `TimedOut`, while
  `lsp::tests::pre_warm_spawns_the_server_before_any_edit` and
  `json_rpc_error_responses_are_forwarded_not_discarded` reported "the python3
  language server is not available"; all passed alone and next run.
- `a_timeout_fails_the_call_but_a_non_zero_exit_does_not` flaked once under load
  (2026-11-29, local Windows, full workspace run): its PowerShell case found no
  unfinished line, only the timeout notice; passed 3× alone. Likely PowerShell
  starts too slowly under load to print before the timeout kills it.
- `config_mutation_path_style_host_forwarding` failed once in the parallel
  workspace suite; next time, run it with `--no-fail-fast` into a log file, and
  list the hrdr-app lib tests that write config without `with_test_env`'s lock;
  detail in [testing.md](../testing.md#config-mutation-flake).
- Theoretical, never seen (found by reading, 2026-12-26):
  `only_an_unheld_sandbox_is_abandoned` (hrdr-test-support) expects a dropped
  file lock to be free at once, but under `cargo test` a child forked by a
  sibling test while the file is open holds it until its exec. If it fails
  there, move the test to a binary of its own.
- `nurture::tests::armed::fatal_failure_mid_loop_settles_the_row_with_an_error_and_releases_the_lock`
  (hrdr-agent) failed once in a full workspace nextest run on 2027-01-01:
  "registration is gone" (`crates/hrdr-agent/src/nurture/tests/armed.rs`). The
  test waits until `lock_holder` reports the lock free and then asserts the
  armed registration file is gone, so the lock release can be observed before
  the registration is removed; passed 5× alone.
- `app::e2e::statusline::the_status_row_is_flush_against_the_input_box_unless_padded`
  (hrdr-tui) failed once in a full workspace nextest run on 2027-01-01: line
  `17` vs `16` for `"ping one"` "sits on the same row in both styles"
  (`crates/hrdr-tui/src/app/e2e/statusline.rs`); passed 5× alone (0.10 s).
  Load-dependent — one row above the user message differed between the snug and
  padded frames.

**What it takes:** attribution or a recurrence with a log for each; PowerShell
needs startup time or a repro; root-cause the Windows native-pipe failures.
