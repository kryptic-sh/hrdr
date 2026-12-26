# Starting the TUI without a terminal exits 0 and says nothing

2026-12-26.

**Open:** `hrdr usage </dev/null` with its output redirected prints nothing and
exits 0, although `usage` is no subcommand and nothing was done: the words are
taken as the TUI's first command, and the TUI ends at once. A script or an agent
that guesses a subcommand reads that as success. `hrdr usage --help` does the
same, because words after the command belong to it. In a shell without a
controlling terminal the message was only
`Error: No such device or address (os error 6)`.

**What it takes:** when the TUI is asked for and standard input or output is not
a terminal, exit with an error that says so and names `hrdr run`; a test for
each. A single unknown word followed by `--help` could also get a hint.

**Evidence:** run on 2026-12-26 with hrdr 0.35.0 on Linux. On the tree nothing
checks for a terminal: the `None` arm in `apps/hrdr/src/main.rs` passes the
words to `hrdr_tui::run` (`crates/hrdr-tui/src/lib.rs`), where
`TerminalGuard::enter` only enables raw mode, and crossterm falls back to
`/dev/tty`. The check belongs in that arm or at the top of `run`. The exit 0 was
not reproduced from the code.
