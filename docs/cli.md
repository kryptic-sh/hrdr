# CLI usage

Command-line examples, directory trust, and request logging.

## Usage

```bash
# interactive TUI (keybindings and slash commands: tui-guide.md)
hrdr

# vim keybindings in the input pane instead
hrdr --vim

# start the TUI with a command already run — anything the input box takes:
hrdr /new                     # a fresh session, not the auto-resumed one
hrdr /model                   # open the model picker on the way in
hrdr /resume                  # pick a session to come back to
hrdr ':review src/lib.rs'     # invoke a command
hrdr '!git status'            # run a shell escape, output into the transcript
hrdr "why is the build slow"  # open the session with a message to the model

# one-shot headless run, streamed to stdout
hrdr run "add a --json flag to the status command"

# scripting/CI: NDJSON events, no chrome, bounded budget
hrdr run --json --max-steps 20 "bump the patch version" | jq -r 'select(.type=="text").text'
hrdr run --quiet "summarize the failing tests"

# cap the estimated spend (USD, incl. sub-agents; priced from models.dev)
hrdr run --max-cost 0.50 "audit the error handling"
```

Keybindings and slash commands are in [TUI guide](tui-guide.md#keybindings) and
[Slash commands](tui-guide.md#slash-commands). For `hrdr run` exit codes and
`--json` events, including the `{"type":"steer","text":…}` line, see
[Headless runs](sessions.md#headless-runs).

**Directory trust.** Before a session starts, hrdr decides whether the working
directory's files may steer the agent (`AGENTS.md`, project commands and skills,
and project agent files). The bare TUI asks in a directory not yet in the trust
store and remembers a yes in `$XDG_DATA_HOME/hrdr/trusted-dirs`; a decline is
not remembered, so the next start asks again. `--trust` or `--trust-always`
skips the question. `hrdr models` runs no agent: without a trust flag it still
proceeds, and the directory is not trusted, so its agent files are not read.
`hrdr run` has nobody to answer and refuses before any model call: exit `6`
(`run_exit::CONFIG`), one refusal message on stderr after any config warnings,
and with `--json` an `error` event of kind `config` with the same message,
naming the directory and the ways out. `--trust` trusts the working directory
for this process only and records nothing; `--trust-always` trusts it for this
process and records it in the trust store like the prompt's trusted answer. Both
flags are accepted by the bare TUI, `hrdr run` and `hrdr models`, conflict with
each other, are refused on `hrdr hub` and `hrdr __peer`, and have no config key
or environment variable; a directory already in the store proceeds and leaves
the store unchanged. On `hrdr run` put every flag before the prompt — trailing
words are the prompt, `--sandbox jail` included. An explicit `jail` sandbox
(`--sandbox jail`, `sandbox = "jail"`, or `HRDR_SANDBOX=jail`) is the documented
way to audit code you do not trust: while the directory is untrusted, `hrdr run`
proceeds jailed instead of refusing. `jail` applies to every agent; see
[docs/sandbox.md](sandbox.md#jail). A sandbox flag also overrides the mode a
profile declares: see [precedence](sandbox.md#precedence).

For debugging harness ⇄ server disagreements, `HRDR_LOG_REQUESTS=<path>` appends
every chat request body, raw SSE line, and non-2xx response to the file as
JSON-per-line. On Unix hrdr sets the file to 0600 (owner-only) each time it
opens it, including a file that already existed. On Windows no explicit ACL is
set: a new file inherits the ACLs of the directory you point it at, and an
existing file keeps its own. The log contains raw request/response data
including anything sent to or returned by the provider, so on any platform keep
it under a directory only you can read. When it reaches 10 MiB it rotates: the
active file is renamed to `<path>.1` (replacing any previous `.1`) and a fresh
active file is started, which keeps the newest entries and holds disk use to
about 2× the cap (≈20 MiB). If the rotation fails, hrdr warns once and stops
logging.
