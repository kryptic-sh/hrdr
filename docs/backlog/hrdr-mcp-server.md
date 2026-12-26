# `hrdr mcp`: hrdr as an MCP server

Raised 2026-12-26 by the owner.

**Open:** any harness that speaks MCP (Claude Code, Codex, opencode,
Antigravity, hrdr itself) should be able to run hrdr agents, and to come back to
the same session later. A coder sent back with review findings then keeps its
context, which `hrdr run` cannot do.

**Decided (owner, 2026-12-26):**

- It is built into hrdr, as `hrdr mcp`, not a separate bridge or plugin.
- `hrdr mcp` and [`hrdr acp`](hrdr-as-acp-agent.md) are thin translators over
  one seam that starts, sends to, resumes, cancels, lists and saves sessions.
  That seam is [plan 28](agent-seam-transport-agnostic.md)'s, not a second one.
- Order: the seam, then `hrdr mcp`, then `hrdr acp`.

**What it takes:** a plan, then the slices. It has to cover:

- short calls: start returns a session id at once, wait returns after a bounded
  time, status and report work at any time, since a client may time out a long
  call (check each harness's real limits);
- a run that goes on when the client closes, and what then owns the process;
- nobody to answer a permission question: what is refused, and how the report
  says so;
- two writers in one directory: warn or refuse;
- hrdr's config decides on sandbox, trust and `max_cost`; a caller can loosen
  none of them.

**Evidence:** `crates/hrdr-agent/src/acp/mcp_bridge.rs` already serves some of
hrdr's tools over loopback HTTP MCP to the ACP agents that hrdr drives;
`apps/hrdr/src/cli.rs` has no `mcp` subcommand.
