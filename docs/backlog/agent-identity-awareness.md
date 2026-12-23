# Agent identity awareness: tell the model its `provider://model`, and report the spawned sub-agent's model

Raised 2026-12-18.

**Open:** (1) at session start the system prompt/identity should tell the agent
it is running as `provider://model` (so it knows what a sub-agent inherits with
`model: inherit`); (2) when the model/provider is switched mid-session, the next
message sent must carry the new `provider://model` identity (e.g. start on
`deepseek://deepseek-v4.1-flash`, switch to `go://claude-opus-5.5` — the model
must know before delegating with `model: inherit`); (3) the sub-agent spawn tool
(`agent`) must report the model it spawned.

**What it takes:** work in `prompt.rs`/system prompt rendering,
`Agent::set_model_ref` / `switch_model_ref` + next-request message injection,
and the spawn tool's response text; not implemented.

**Evidence:** `environment_section` (`crates/hrdr-agent/src/prompt.rs`) lists
tools/OS/date/shell/limits/cwd only; `templates/base.md` has no identity line;
`switch_model_ref` (`agent_impl/model.rs`) pushes no note; `spawn_background`
(`delegation/worker.rs`) returns no model.
