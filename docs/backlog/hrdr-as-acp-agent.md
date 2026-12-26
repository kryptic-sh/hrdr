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

**First use (owner, 2026-12-26):** resuming the coder and reviewer of a slice.
Each `hrdr run` starts from nothing, so a coder sent back with findings, or a
reviewer checking the fixes, has to read everything again. Over ACP a caller
keeps the session id and comes back to the same session in a later process. The
plan must therefore cover, as a must and not an extra:

- sessions that are saved and can be loaded or resumed after the process ended,
  with their agent profile, model, sandbox mode and working directory;
- a caller without an ACP client of its own (a shell, another harness): what
  drives a session from a command line and prints the reply and the session id.

**What it takes:** settle the design points in a plan, then implement it.

**Recommendation (not an answer):** hrdr reads and writes files itself, inside
its own sandbox, with the client's `fs/*` as a later option; hrdr's config sets
the sandbox and `max_cost`, and a client can loosen neither; a sub-agent
surfaces as a tool call with progress, once the plan has checked that ACP has
nothing better for it.

**Evidence:** `apps/hrdr/src/cli.rs` has no `Acp` subcommand; no server-side
initialize/session/prompt handlers.
