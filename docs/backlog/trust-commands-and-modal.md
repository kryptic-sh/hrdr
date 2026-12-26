# `/trust` and `/trust revoke`; no way to answer the trust question mid-session

Raised 2026-08-02.

**Open:** two trust-gate interface gaps:

- `/trust` lists the store; `/trust revoke [path]` removes a directory (default:
  the cwd) through a new untrust function in `hrdr_agent::trust`; the running
  session keeps its trust until restart and says so. Today `hrdr_agent::trust`
  has no `untrust` function, so undoing an answer means editing the store by
  hand. What it takes: trust store removal function, slash commands and tests;
  detail in `docs/security.md#trust-gate-decisions`.
- There is no way to answer the trust question mid-session: the trust menu needs
  the terminal, which the TUI owns once it starts, so the only answer available
  to `/cwd` is "no" — a user who wants to move into a new directory has to start
  hrdr there. Closing it means a TUI modal on the `CommandHost` seam
  (`begin_*`), a bigger change than the gate itself.

**Evidence:** `crates/hrdr-agent/src/trust.rs`,
`docs/security.md#trust-gate-decisions`.

**What it takes:** trust store removal function, slash commands and tests; plus
the TUI modal. Trust mode lives on `SessionServiceConfig.trust` and the resume
re-check in [plan 28](../plan/28-agent-seam.md) slices 1–2;
`hrdr mcp`/`hrdr acp` trust gate decisions are in
[plan 33](../plan/33-hrdr-mcp.md) and [plan 34](../plan/34-hrdr-acp.md).
