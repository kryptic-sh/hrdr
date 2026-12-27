# `!command` shows no output and starts a model turn

Raised 2026-12-27.

**Open:** `!ls` leaves only "background task #1 finished" in the transcript; the
output is behind `F3`. The model then answers by itself, which costs a request.

**Decided (owner, 2026-12-27):** the output stands in the transcript, and the
model sees it too: it goes along with the user's next message, so the command
alone starts no turn.

**What it takes:** `app/user_shell.rs` and `maybe_deliver_background` in
`crates/hrdr-tui`, `docs/tui-guide.md`, and the same rule for the hub
([hub-remote-slash-and-shell-output](hub-remote-slash-and-shell-output.md)). The
output keeps today's bound and spool file, a resumed session still has it, and a
command that ends while a turn runs waits for the next message as well.
