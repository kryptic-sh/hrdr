# hrdr as an ACP agent: `hrdr acp`

Raised 2026-12-21; deferred by the owner (2026-12-22) until picked up.

**Open:** add an agent side on stdio so ACP clients (Zed, other editors, other
harnesses, hrdr itself as a provider) can drive hrdr. `hrdr run` (one-shot,
`--json` stream) stays as is. The deferral, scope and open design points
(whether file reads/writes use the client's `fs/*`, how the sandbox and
`max_cost` apply, how sub-agents surface) are in
[docs/architecture.md#acp-agent-mode](../architecture.md#acp-agent-mode).

**What it takes:** settle the design points in a plan, then implement it.

**Evidence:** `apps/hrdr/src/cli.rs` has no `Acp` subcommand; no server-side
initialize/session/prompt handlers.
