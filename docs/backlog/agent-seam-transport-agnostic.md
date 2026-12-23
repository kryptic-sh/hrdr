# A transport-agnostic agent seam (plan 28)

Raised 2026-12-20.

**Open:** everything a frontend does with an agent — commands in (prompts, slash
commands, cancel, model switch, approvals/`ask` answers) and events out
(`AgentEvent`, state, usage) — should go through one agent interface carried by
a transport; local sessions use an in-memory transport, the hub uses the hub
protocol (TCP over the network with Noise IK + Ed25519 auth), and the
hub-as-network-stack rules are in [plan 24](../plan/24-transcript-core.md). TUI
and hub PWA become two clients, with no agent logic reimplemented.
`Transport`/`InProcess`/`NetworkTransport` in `seam.rs` are unused by production
paths and are deleted, the prompt command becoming `MessageRouter::send` (plan
26).

**What it takes:** build the interface and transports after the seam review
sizes it; goes with the typed input queue, transcript core and one message
router. Direction and slices in [plan 28](../plan/28-agent-seam.md).

**Evidence:** plan 28 planned; `docs/messaging.md#decided-one-message-router`;
today TUI drives the agent directly (`Arc<Mutex<Agent>>`, `TurnMsg`,
`CommandHost`) and the hub reaches it through `App::forward_agent_event_to_hub`.
