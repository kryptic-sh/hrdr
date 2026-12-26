# Vim halves of completion tests do not press Enter in the popup

Raised 2026-12-26.

**Open:** the completion tests that run in both editors send with `send_typed`
(`crates/hrdr-tui/src/app/e2e/harness.rs`). In vim that presses `Esc` first,
which closes the popup. So for a complete name or value they show that it is
sent, not that `Enter` in the open popup leaves it alone; only
`enter_after_a_finished_command_in_vim_insert_is_a_newline` does, for three
commands.

**What it takes:** in vim, press `Enter` in the popup, assert the newline, then
send, in the tests of `crates/hrdr-tui/src/app/e2e/completion.rs` that use
`send_typed`.
