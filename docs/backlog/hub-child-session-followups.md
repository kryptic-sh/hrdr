# Hub child-session follow-ups (hub-tui-parity Slice 6)

Raised 2026-12-20.

**Open:** restored/finished durable child history and backfill
([transcript-core](../plan/transcript-core.md) and
[hub-tui-parity](../plan/hub-tui-parity.md) Slices 7–9, which need the hub
durable store), and deferred sub-agent prompt/cancel control (view-only since
2026-12-20). 6a-3 landed 2027-01-02: the PWA nests a child under its parent and
switches between the main transcript and its children. 6a-2 TUI forwarding is
deleted by [agent-seam](../plan/agent-seam.md) slice 5.1: the host streams every
agent's canonical records. Child identity is the durable `SubagentId`, not
`task#N`. The protocol is v6 (`HUB_PROTOCOL_VERSION = 6`); re-plan on the
[transcript-core](../plan/transcript-core.md) transcript core and
[agent-seam](../plan/agent-seam.md) seam.

**What it takes:** the history/backfill work on
[hub-tui-parity](../plan/hub-tui-parity.md) Slice 6, once the hub durable store
(Slices 7–9) exists; no new forwarding-based slice before the seams land.

**Evidence:** `crates/hrdr-agent/src/hub/protocol.rs`,
[hub-tui-parity](../plan/hub-tui-parity.md) Slice 6;
`docs/plan/transcript-core.md`, `docs/plan/agent-seam.md`.
