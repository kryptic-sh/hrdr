# Tests that a slow machine can turn red, or green for nothing

Raised 2026-12-26.

**Open:** these tests take a short time limit as proof of something else. "seen"
ones went wrong on their own; "shown" ones gave the false result with a child
started 6 s late.

Can pass while the thing they check is broken:

- `a_jailed_run_starts_neither_…`, `a_prisoner_run_starts_neither_…`
  (`headless.rs`), shown: a language server has `PROBE_MARKER_LIMIT` to leave
  its marker. A longer limit is paid on every run, and
  `a_jailed_agent_builds_no_language_server_and_connects_no_mcp` has the check.
- `the_context_window_is_probed_from_the_endpoint_on_startup`
  (`e2e/startup.rs`): no answer within 300 ms counts as "no request was made".
- `background_shell_cancel_notify_terminates_without_result` (shell tests):
  looks 150 ms after the cancel, and never checks that the command ended; its 5
  s bound proves nothing.

Can fail although nothing is broken:

- `codex_inbound_wake_forwards_verified_framed_message_to_codex_queue`, shown:
  waits 5 s for a script, twice.
- `the_same_config_outside_jail_starts_both_…` (`headless.rs`): if the language
  server starts over 5 s after the MCP server.
- The 5 s waits for the context probe in `e2e/startup.rs`, and the shipped 2 s
  wire `DEADLINE` in `e2e/messaging.rs`.
- Elapsed time read as "did not block": `a_save_without_attachments_…` (1 s;
  seen twice on 2026-12-27, up to 2.7 s: fix it first),
  `permanent_refusal_removes_outbox_file_…` (1 s; seen, 1.16 s),
  `emit_drops_excess_…` (2 s) and the retired-server check in `lsp.rs` (1 s).
- `ctrl_g_returns_from_the_editor_to_a_live_tui` (`tui_pty.rs`): seen once on
  2026-12-27 under many builds, then green 39 times. Keep its output next time.
- `a_symlink_to_a_device_is_refused_without_reading_it` and the `/dev/zero` case
  of `git_branch`: 2 s. A longer limit lets a broken guard read `/dev/zero` for
  longer.

From the review of #48: name the bare `60` in `bounded_call` and the 3000 in the
`Esc` test, and give its survivor (4 s) the 10 s that `Grandchild` has.

**What it takes:** a minute's limit where a wait ends early on success, else
something to observe: the spawn, the mock's requests, the lock. The pattern for
tests that kill a process is in
[testing.md](../testing.md#test-writing-know-how).
