# Hub child-session follow-ups (plan 21 Slice 6)

Raised 2026-12-20.

**Open:** remaining after 6a-1 wire/server/client: 6a-2 TUI forwarding of
sub-agent registration/events/retire, 6a-3 PWA child transcript/selector UI
showing sub-agent transcripts and status, restored/finished durable child
history and backfill (plan 24/21 Slices 7-9), and deferred sub-agent
prompt/cancel control (currently view-only). Key each forwarded child by its
session id so pane key and `task#N` are one number:
`HubChildRegistration::child_id` is an opaque string the caller picks, and
nothing outside `hub/` registers a child yet. The protocol is now v5
(`HUB_PROTOCOL_VERSION = 5`); re-plan on the plan 24 transcript core and plan 28
seam.

**What it takes:** the pending slices on [plan 21](../plan/21-hub-tui-parity.md)
Slice 6; no new forwarding-based slice before the seams land.

**Evidence:** `crates/hrdr-agent/src/hub/protocol.rs`, plan 21 Slice 6;
`docs/plan/24-transcript-core.md`, `docs/plan/28-agent-seam.md`.
