# `AgentEntry.model` still splits the model identity

Raised 2026-12-20.

**Open:** `AgentEntry.model: String` plus `provider: Option<String>`
(`registry/entry.rs`); production always fills `provider`, only tests pass
`None`, and the TUI rebuilds the pair with `unwrap_or_default()`.
`HubSessionRegistration` / `HubChildRegistration` carry separate
`provider`/`model` strings.

**What it takes:** change `AgentEntry.model` to `ModelRef`, remove `provider`,
and send one model string on the hub registration/child wire (a protocol break).

**Evidence:** `crates/hrdr-agent/src/registry/entry.rs`,
`crates/hrdr-agent/src/hub/protocol.rs`; seam review 2026-12-20.
