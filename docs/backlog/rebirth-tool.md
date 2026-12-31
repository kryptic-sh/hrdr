# Rebirth: restart the running session in place

2026-12-31.

**Open:** add a main-agent-only `rebirth` tool that gracefully ends the running
TUI, saves and re-execs hrdr, and resumes the same session with its todo list,
goal, messages and profile intact. It should refuse while sub-agents are running
(and, per the design, while other live work would be lost), so the agent wraps
up work items, commits/parking, and background work first. The motivating use is
upgrading the binary (`cargo install --path ...`) and continuing the task on the
new build.

**What it takes:** a frontend-owned restart request in the tool context, a
main-only tool with precondition checks, TUI graceful-exit/save and relaunch
planning (explicit "resume this session" launch, clean lock handover), and a way
to continue the task after relaunch.

**Decisions waiting on the owner:**

- Continue automatically after relaunch (and does the tool take a note to send
  to the next turn), or resume idle?
- Interactive TUI only, or also headless `hrdr run` / MCP / ACP sessions?
- Relaunch binary choice after `cargo install`: `current_exe` path if present,
  else `hrdr` on `PATH`, or an explicit argument?
- Exact refusal set: running sub-agents, retained/finished sub-agents, active
  background commands/watches, queued input, compaction.

**Evidence:** TUI session save/exit is `save_on_graceful_exit` and the quit path
in `crates/hrdr-tui/src/tui.rs`; session persistence and open-lock handover are
in `crates/hrdr-agent/src/session/` and `hrdr-tui/src/app/session.rs`; main-only
tool registration is gated in `hrdr-agent/src/agent_impl/construction.rs`
(compare `ask` and the `nurture_*` tools); headless runs use
`Persistence::Ephemeral` in `apps/hrdr/src/headless.rs`.
