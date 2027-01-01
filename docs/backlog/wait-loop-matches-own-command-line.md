# A shell wait loop matched its own command line and spun for 24 minutes

_2027-01-02_, seen in a coder sub-agent (`#825`, hub durable store): it wrapped
its gate in
`timeout 1750 bash -c 'while pgrep -f "leak_guar[d]6" >/dev/null; do sleep 20; done' … ~/.cache/leak_guard6.log`.
The `[d]` guard against self-matching fails because the same command line also
names the log file `leak_guard6.log`, which matches the pattern, so the loop
could never exit and burned 24 minutes until a cancel.

**Open:** the prompt already warns against waiting on a pattern that names the
process ("wait on the process, never on a pattern that names it") and the agent
still wrote one, and the shell tool ran it. One stuck call cost a coder round
and a manual cancel.

**What it would take (options):**

- the shell tool detects a `pgrep`/`pkill`/`ps | grep` `-f` pattern that matches
  the command's own text and refuses it with the supported shape in the error
  (`tail --pid=<pid>`, wait on a log line, run in the foreground under
  `timeout`), or
- keep the existing rule but make the refusal a tool-level check rather than a
  prompt instruction the model can miss.

**Evidence:** the cancel of `task#825` and the shell command above (hrdr
session, 2027-01-02); the same waiter shape is already described in the shell
rules.
