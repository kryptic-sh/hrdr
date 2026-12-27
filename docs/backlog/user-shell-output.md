# `!command` shows no output and starts a model turn

Raised 2026-12-27. **Waits on the owner.**

**Open:** `!ls` leaves only "background task #1 finished" in the transcript; the
output is behind `F3`. The model then answers by itself, which costs a request.

**Options:**

- Print the output in the transcript and hand it to the model with the next
  message (recommended: it is what people type `!` for).
- Keep it as it is.

**What it takes:** `app/user_shell.rs` and `maybe_deliver_background` in
`crates/hrdr-tui`, `docs/tui-guide.md`, and the same rule for the hub
([hub-remote-slash-and-shell-output](hub-remote-slash-and-shell-output.md)).
