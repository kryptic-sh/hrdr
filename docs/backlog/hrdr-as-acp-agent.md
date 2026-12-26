# hrdr as an ACP agent: `hrdr acp`

Raised 2026-12-21; taken off hold by the owner on 2026-12-26. Its plan comes
after the README rework, the display clean-up of model-only wrappers and the
event sequence and time work
([transcript core](../transcript-core.md#stable-identity-and-time)).

**Open:** implement [plan 34](../plan/34-hrdr-acp.md): an ACP v1 stable agent on
stdio over [plan 28](../plan/28-agent-seam.md)'s `SessionService` /
`SessionHandle`, so Zed, other editors, other harnesses and hrdr itself as a
provider can drive saved hrdr sessions. `hrdr run` (one-shot, `--json` stream)
stays as is.

**Order (owner, 2026-12-26):** after the shared session seam
([plan 28](../plan/28-agent-seam.md)) and [`hrdr mcp`](hrdr-mcp-server.md), and
beside the TUI and hub steps; a thin translator over that seam, not a second
session host. A session started through one can be resumed through the other, in
a later process, with its agent profile, model, sandbox mode and working
directory.

**Design (in [plan 34](../plan/34-hrdr-acp.md)):** hrdr reads and writes files
itself inside its own sandbox (client `fs/*` ignored in this design);
`hrdr-agent`'s tool gate enforces `no_background`, `no_watches` and
`no_messaging` for ACP; hrdr's config sets the sandbox and `max_cost`, and a
client can only narrow policy; sub-agents surface as capability-gated child
sessions with durable `SubagentId`.

**What it takes:** the six slices in [plan 34](../plan/34-hrdr-acp.md), starting
with shared ACP wire types and then the minimal server on the seam.

**Evidence:** `apps/hrdr/src/cli.rs` has no `Acp` subcommand; no server-side
initialize/session/prompt handlers.
