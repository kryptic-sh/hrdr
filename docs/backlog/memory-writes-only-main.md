# Only the main session writes memories

2027-01-02

The owner wants all memory writes to come from the main session. A sub-agent
reads memories as it needs them, and when it notices something worth saving it
tells the main session about it in its report instead of writing it.

## What is open

- Sub-agents (`agent` / `task`) still register `memory_write`, `memory_edit` and
  `memory_delete` unless their profile is read-only; only the read-only profiles
  lose them. Every write-capable sub-agent can write memory on its own.
- The delegation config hands the sub-agent the parent's memory roots
  (`crates/hrdr-agent/src/delegation/task_tool.rs`, `cfg.memory_roots`), so a
  write it does make lands wherever the parent's would.
- The prompt tells any agent holding `memory_write` to save as it goes, and the
  turn loop nudges for it (`turn_loop.rs` memory nudge, `compaction/trigger.rs`
  pre-compaction nudge). A sub-agent gets the same nudge with no writer.
- Nothing tells a sub-agent to report a memory candidate to the main session, so
  a fact it finds today is either saved by the sub-agent or lost.

## What it would take

- Keep `memory_view` and `memory_search` (reads) in the sub-agent tool set; drop
  `memory_write`, `memory_edit` and `memory_delete` when
  `SessionConfig::delegated` is set, so the rule lives at the boundary rather
  than in the profile list.
- Check what the prompt and nudges derive from the tool set once writes are
  gone: the memory section, the turn-loop nudge and the pre-compaction nudge are
  gated on holding `memory_write` already; the shell-failure note's "save with
  `memory_write`" line needs the same gate.
- Add a sub-agent prompt section: memories are read-only here, and a durable
  fact worth saving goes in the report to the main session, naming the scope,
  the name and the content to save.
- Main-session side: the instructions it already carries to write memories for
  what a sub-agent reports (`agent` tool description or the delegation section
  of the prompt), so the report is acted on and not only read.
- Tests: a delegated config holds read tools and no write tools; the memory save
  section and both nudges stay silent for it; the report instruction appears
  only for a delegated agent.

## Decision

Taken by the owner 2027-01-02. Docs to update with the change: `docs/memory.md`
and `docs/agents.md` (what a sub-agent may write), `docs/prompt.md` if the
prompt section lives there.
