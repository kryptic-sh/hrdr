# Hooks

Post-edit file hooks and agent lifecycle hooks.

## Post-edit hooks

Run a shell command automatically after the agent edits or writes a matching
file — formatters, mostly. The tool re-reads the file after hooks run, so the
diff the model sees (and the text its next edit must match) is the post-hook
content. A failing or hung hook becomes a warning in the tool result, never an
error.

```toml
[[hooks]]
on = "edit"                 # edit | write | * (default: *)
glob = "*.rs"               # optional; name or cwd-relative path
run = "cargo fmt -- {path}" # {path} = quoted file path
timeout_secs = 30           # optional (default 30)

[[hooks]]
glob = "*.{md,ts,json}"
run = "prettier --write {path}"
```

## Lifecycle hooks

A `[[hooks]]` entry with an `event` runs on agent lifecycle events instead of
file edits. The command receives one JSON object on **stdin** describing the
event (plus `HRDR_HOOK_EVENT` / `HRDR_HOOK_TOOL` in its environment) and speaks
through its exit code: **0** proceeds, **2 blocks** the tool call or prompt
(stderr becomes the reason the model sees), and any other failure is a
non-blocking warning. Hooks run sequentially, each bounded by its own
`timeout_secs`.

| `event`         | Fires                                          | Payload extras                 | Special powers                               |
| --------------- | ---------------------------------------------- | ------------------------------ | -------------------------------------------- |
| `pre_tool`      | before a tool call (`on` filters by tool name) | `tool`, `args`                 | exit 2 vetoes the call                       |
| `post_tool`     | after a tool call                              | `tool`, `args`, `ok`, `result` | failures ride back to the model              |
| `user_prompt`   | when a message is submitted                    | `prompt`                       | exit 2 blocks it; stdout injected as context |
| `turn_end`      | after each turn                                | —                              | —                                            |
| `session_start` | when the session opens                         | —                              | —                                            |
| `session_end`   | on quit (after the final save)                 | —                              | —                                            |

```toml
# Veto risky shell commands with your own policy script:
[[hooks]]
event = "pre_tool"
on = "shell"                 # tool-name filter (* = any tool)
run = "./scripts/check-command.py"   # reads the JSON payload from stdin

# Remind the model of house rules on every prompt:
[[hooks]]
event = "user_prompt"
run = "echo 'Remember: conventional commits only.'"

# Ping when a turn finishes:
[[hooks]]
event = "turn_end"
run = "notify-send hrdr 'turn done'"
```

Sub-agents inherit the same hooks, so a `pre_tool` policy also governs delegated
work — except a jailed sub-agent, which runs no hook. Neither post-edit nor
lifecycle hooks run when the effective sandbox mode is `jail`: they run outside
the sandbox with the open folder as their working directory, so a jailed agent
registers none, one notice when hooks are configured says so (for the session's
agent at the start, and a jailed sub-agent in its own transcript), and a
`pre_tool` or `user_prompt` guard neither runs nor blocks. A resume into jail
replaces the agent: a `session_start` hook still running then is killed, and
those after it do not run — a `turn_end` hook is stopped the same way, and the
new jailed agent registers none of either.
