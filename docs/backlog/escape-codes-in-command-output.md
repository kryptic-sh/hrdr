# Colour codes in command output show as escape characters

Raised 2026-12-28.

**Open:** a `!command` that colours its output (`!ls --color=always`) shows the
escape sequences as visible characters, `·[31m` and the like, in its transcript
block and in the background panel and `/background` popup. The model reads the
raw sequences too.

**Evidence:** `App::user_shell_command` passes `keep_ansi: true` to
`start_user_command`, so `run_streamed_command` keeps each line as printed, and
the render sanitizer draws ESC as a visible cell
(`a_hostile_shell_outputs_esc_never_reaches_the_terminal_buffer`).

**What it takes:** either strip the sequences (`keep_ansi: false`), or draw them
as colours in the block and the panel (the SGR parser in
`crates/hrdr-tui/src/ansi.rs`) and strip them from the model's copy.
