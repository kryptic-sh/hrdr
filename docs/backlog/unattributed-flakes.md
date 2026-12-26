# Unattributed flakes: tool round, nextest shell/watch, native pipe, messaging/IPC, PowerShell timeout, config mutation

Raised 2026-10-09.

**Open:** six unattributed or unreproduced flakes, and one theoretical:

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
  workspace suite at `host.info_log.last().unwrap()`; serial and nextest pass.
  An empty `info_log` means `persist_setting` succeeded, so something rewrote
  `config.toml` mid-test; the test now reports the file's contents (or
  `NotFound`) when the save succeeds. Next time, run the workspace suite with
  `--no-fail-fast` into a log file and list hrdr-app lib tests that write config
  without `with_test_env`'s lock; detail in
  `docs/testing.md#config-mutation-flake`.
- Theoretical, never seen to fail (found by reading, 2026-12-26):
  `only_an_unheld_sandbox_is_abandoned` (hrdr-test-support) drops a file lock
  and expects it to be free at once. The lock belongs to the open file, and a
  sibling test in the same process (`cargo test`; nextest gives each its own)
  starts a child (`the_workspace_root_follows_the_run_time_manifest_dir`): a
  child forked while the file is open keeps the lock until its exec, so the
  check could find it still held. If it fails there, move the test to a binary
  of its own.

**What it takes:** attribution or a recurrence with a log for each; PowerShell
needs startup time or a repro; root-cause the Windows native-pipe failures.
