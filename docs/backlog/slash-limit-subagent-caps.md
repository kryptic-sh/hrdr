# Slash command to change sub-agent concurrency limits

Raised 2026-12-18.

**Open:** add a slash command (e.g. `/limit` with `/limits` alias; pick final
names per AGENTS.md, register in `SLASH_COMMANDS` + `HELP_GROUPS`) taking a
limit name, a value, and an optional scope `session|global`:
`/limit readonly 2 session`, `/limit write 4 global` (accept full config keys
`max_readonly_subagents` / `max_write_subagents` and short names in completion).
Bare `/limit` lists current effective values and their source (session override
/ global config / default). `global` persists to `config.toml`; `session`
overrides only the current session and is recorded in `SessionState` so resume
restores it; `/new` clears the session override and takes the global value.
Applying a change while running must update the live `SubagentSlots`/delegation
runtime caps and handle lowering below the currently running count. The default
scope when omitted is the owner decision
[slash-limit-default-scope](slash-limit-default-scope.md).

**What it takes:** command, persistence, runtime slot updates and tests listed;
not implemented.

**Evidence:** `AgentConfig` (`max_readonly_subagents`, `max_write_subagents`),
`SubagentSlots` (`delegation/slots.rs`), `DelegationRuntime`.
