# Main-agent tool to switch the model on a sub-agent

Raised 2026-12-18.

**Open:** the main agent needs a tool to change the model/provider of an
existing sub-agent (like `session_message` with `target: task#<id>` but for
identity), rather than only choosing a model at spawn time (`agent`'s `model`
argument via `apply_task_overrides`). Live sub-agents hold their `Agent` behind
`Arc<Mutex<Agent>>` in the delegation worker, so a switch must be delivered
safely (or queued until the turn ends), validated through `Agent::validate_ref`
/ `set_model_ref` / `switch_model_ref`, and reflected in the registry entry,
pane chrome, saved session, `PersistedSubagentRun`, and read-only sub-agent
rules. Decide whether it applies to retained/restored/finished runs, and whether
it takes an id like `session_message` targets/`agent_release`.

**What it takes:** design the tool surface and delivery path; not implemented or
planned in detail.

**Evidence:** no tool changes a live sub-agent's model;
`Agent::validate_ref`/`set_model_ref`/`switch_model_ref` exist only on the
session agent.
