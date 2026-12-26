# Hub child-session follow-ups (plan 21 Slice 6)

Raised 2026-12-20.

**Open:** remaining after 6a-1 wire/server/client: 6a-3 PWA child transcript/
selector UI showing sub-agent transcripts and status, and restored/finished
durable child history and backfill (plan 24/21 Slices 7–9), and deferred
sub-agent prompt/cancel control (currently view-only). 6a-2 TUI forwarding is
deleted by [plan 28](../plan/28-agent-seam.md) slice 5.1: the host streams every
agent's canonical records. Child identity is the durable `SubagentId`, not
`task#N`. The protocol is v5 (`HUB_PROTOCOL_VERSION = 5`); re-plan on the plan
24 transcript core and plan 28 seam.

**What it takes:** 6a-3 and the history/backfill work on
[plan 21](../plan/21-hub-tui-parity.md) Slice 6; no new forwarding-based slice
before the seams land.

**Evidence:** `crates/hrdr-agent/src/hub/protocol.rs`, plan 21 Slice 6;
`docs/plan/24-transcript-core.md`, `docs/plan/28-agent-seam.md`.
