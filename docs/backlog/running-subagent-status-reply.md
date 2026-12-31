# A status request to a running sub-agent gets no answer until it finishes

2026-12-31.

**Open:** when the main agent calls `session_message` with `target: "task#<id>"`
asking a running sub-agent for a status update, the instruction is queued to the
sub-agent as a normal user-like prompt (`AgentRegistry::send_prompt` /
`Router::deliver_prompt`), not as a request that must answer immediately. The
parent gets the immediate activity snapshot in the tool reply
(`delegation/steer.rs`), but the sub-agent itself usually answers only in its
next model turn or at its final report, so the parent learns nothing mid-run.
Workaround: tell the sub-agent explicitly to reply through the seam
(`session_message` with `target: "main"`) and then continue.

**What it takes:** choose how a running sub-agent's status reaches its parent
mid-run and add the behaviour or guidance plus tests.

**Options:**

- **Dedicated status-request path:** add a request kind or tool that makes the
  sub-agent answer through the message seam without treating the request as an
  ordinary steering instruction.
- **Document the seam convention:** update the delegation prompt and
  `docs/agents.md` to tell the main agent to ask for a reply via
  `session_message` `target: "main"` and expect the sub-agent to continue
  afterward.

**Evidence:** `session_message`'s sub-agent schema and routing in
`crates/hrdr-agent/src/session_tools.rs`, `AgentRegistry::send_prompt`, and the
documented activity reply in `docs/agents.md`
(`What the parent sees of a running sub-agent`).
