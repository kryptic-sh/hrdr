# A build under `gatr` outlives the shell tool's default timeout

Raised 2026-12-21; logged for discussion, not a decided change.

**Open:** in a 2026-12-21 headless run, a foreground
`gatr job -- cargo clippy …` was killed at the shell tool's default 300 s
("command timed out after 300s; process killed") while it waited for or ran a
build; the model then re-ran it. `templates/shell.md` already says a command
that may wait on a lock runs in the background, and the model did not follow it.

**What it takes:** owner discussion with options: a longer default timeout for
commands that start with `gatr`, the timeout error suggesting
`background: true`, or leave it to the prompt.

**Options:** a longer default timeout for commands that start with `gatr`, the
timeout error suggesting `background: true`, or leave it to the prompt.

**Recommendation (not an answer):** have the timeout error suggest
`background: true` and keep the default timeout — `templates/shell.md` already
says a command that may wait on a lock runs in the background.

**Evidence:** shell tool default timeout, `templates/shell.md` background/lock
guidance; headless run log.
