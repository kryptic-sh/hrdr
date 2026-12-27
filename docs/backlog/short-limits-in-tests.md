# Tests that a slow machine can turn red, or green for nothing

Raised 2026-12-26.

**Open:** these tests take a short time limit as proof of something else. None
was seen to go wrong on its own, except those marked "seen"; "shown" ones gave
the false result with a child started 6 s late.

Can pass while the thing they check is broken:

- `a_jailed_run_starts_neither_…` and `a_prisoner_run_starts_neither_…`
  (`apps/hrdr/tests/headless.rs`), shown: they give a language server 5 s
  (`PROBE_MARKER_LIMIT`) to leave its marker. With the jail check removed and
  Python 6 s late, both pass. A longer limit is paid in full on every run, and
  `a_jailed_agent_builds_no_language_server_and_connects_no_mcp` has the check.
- `the_context_window_is_probed_from_the_endpoint_on_startup`
  (`e2e/startup.rs`): no answer within 300 ms counts as "no request was made".
- `background_shell_cancel_notify_terminates_without_result`
  (`tools/shell/tests.rs`): looks 150 ms after the cancel, and does not check
  that the command ended. Its 5 s bound proves nothing.

Can fail although nothing is broken:

- `codex_inbound_wake_forwards_verified_framed_message_to_codex_queue`
  (`messaging/adapter.rs`), shown: waits 5 s for a script, twice.
- `the_same_config_outside_jail_starts_both_…` (`headless.rs`): only if the
  language server starts more than 5 s after the MCP server. Both 6 s late
  passes.
- The 5 s waits for the context probe in `e2e/startup.rs`.
- `e2e/messaging.rs`: messages travel under the shipped 2 s wire `DEADLINE`.
- Elapsed time read as "did not block": `a_save_without_attachments_…`
  (`session/tests.rs`, 1 s; seen, twice on 2026-12-27, up to 2.7 s on a busy
  machine: fix it first), `permanent_refusal_removes_outbox_file_…`
  (`messaging/outbox.rs`, 1 s; seen, 1.16 s), `emit_drops_excess_…`
  (`hrdr-tools`, `lib.rs`, 2 s) and the retired-server check in `lsp.rs` (1 s).
- `ctrl_g_returns_from_the_editor_to_a_live_tui` (`apps/hrdr/tests/tui_pty.rs`):
  seen once on 2026-12-27, after 4.2 s, while many builds started at once; then
  green in 39 runs in a row. Its output was not kept: keep it the next time.
- `a_symlink_to_a_device_is_refused_without_reading_it` (`file_read.rs`) and the
  `/dev/zero` case of `git_branch` in `hrdr-app`'s `util.rs`: 2 s. A longer
  limit lets a broken guard read `/dev/zero` into memory for longer.

From the review of #48: name the bare `60` in `bounded_call` and the 3000 in the
`Esc` test, and give the `Esc` test's survivor (4 s) the time that `Grandchild`
has (10 s).

**What it takes:** a limit of a minute where a wait ends early on success, and
elsewhere something to observe: the spawn, the mock's requests, the lock.

**Evidence:** the test names above. `docs/testing.md`, "Test-writing know-how",
has the pattern for tests that kill a process.
