# hrdr as an ACP agent: `hrdr acp`

Raised 2026-12-21; taken off hold by the owner on 2026-12-26. Its plan comes
after the README rework, the display clean-up of model-only wrappers and the
event sequence and time work
([transcript core](../transcript-core.md#stable-identity-and-time)).

**Open:** add an agent side on stdio so ACP clients (Zed, other editors, other
harnesses, hrdr itself as a provider) can drive hrdr. `hrdr run` (one-shot,
`--json` stream) stays as is. The scope and open design points (whether file
reads/writes use the client's `fs/*`, how the sandbox and `max_cost` apply, how
sub-agents surface) are in
[docs/architecture.md#acp-agent-mode](../architecture.md#acp-agent-mode).

**Order (owner, 2026-12-26):** it comes after the shared session seam (plan 28)
and [`hrdr mcp`](hrdr-mcp-server.md), and is a thin translator over that seam: a
session started through one can be resumed through the other, in a later
process, with its agent profile, model, sandbox mode and working directory.

**What it takes:** settle the design points in a plan, then implement it.

**Recommendation (not an answer):** hrdr reads and writes files itself, inside
its own sandbox, with the client's `fs/*` as a later option; hrdr's config sets
the sandbox and `max_cost`, and a client can loosen neither; a sub-agent
surfaces as a tool call with progress, once the plan has checked that ACP has
nothing better for it.

**Evidence:** `apps/hrdr/src/cli.rs` has no `Acp` subcommand; no server-side
initialize/session/prompt handlers.
