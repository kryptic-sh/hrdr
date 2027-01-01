# A status request to a running sub-agent gets no answer until it finishes

2026-12-31.

**Open:** a dedicated mid-run status-request path is not designed. The
convention is documented in the delegation prompt and `docs/agents.md`: a steer
through `session_message` with `target: "task#<id>"` is queued to the sub-agent
as a normal user-like prompt (`AgentRegistry::send_prompt` /
`Router::deliver_prompt_to`), the parent's tool reply is only an activity
snapshot (`delegation/steer.rs`), and to get a mid-run answer the parent must
tell the sub-agent to reply through `session_message` with `target: "main"` and
then continue its task. Otherwise the sub-agent answers at its next model turn
or final report. Owner decision (2026-12-31): document the convention now,
design the dedicated path later.

**What it takes:** choose how a running sub-agent's status reaches its parent
mid-run without relying on the parent instructing it to reply through the seam,
and add the behaviour plus tests.

**Options:**

- **Dedicated status-request path:** add a request kind or tool that makes the
  sub-agent answer through the message seam without treating the request as an
  ordinary steering instruction.
- **Rely on the documented convention:** keep the prompt and `docs/agents.md`
  guidance and close this item if no dedicated path is wanted.

**Evidence:** `session_message`'s sub-agent schema and routing in
`crates/hrdr-agent/src/session_tools.rs`, `AgentRegistry::send_prompt`, the
documented activity reply and reply-via-seam convention in `docs/agents.md`
(`What the parent sees of a running sub-agent`), and the delegation prompt's
status-reply bullet in `crates/hrdr-agent/src/templates/delegate.md`.
