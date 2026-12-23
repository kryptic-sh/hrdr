# One canonical transcript event: four `AgentEvent` copies, dead `HubEvent::UserMessage`, dropped hub forwards

Raised 2026-12-20.

**Open:** three related transcript-event defects:

- Four hand-written copies of `AgentEvent` exist —
  `transcript_log::Record::from_event`/`as_event` (session `.jsonl`),
  `App::forward_agent_event_to_hub` (`HubEvent`), `event_json`
  (`apps/hrdr/src/headless.rs`, `hrdr run --json`) and the `apply_event` fold;
  field names drifted (`msg`/`message`/`text`, `chunk`/`text`,
  `steered`/`steer`). `record_event_on_entry` (`registry/record.rs`) holds a
  notice that lands mid-reasoning so a thought is not split, but only the
  registry log and `.jsonl` see that order — the hub gets the raw order. The
  `apply_event` fold stays separate (its decline still holds).
- `HubEvent::UserMessage` is dead: emitted only in hub tests; the PWA's
  `switch (ev.kind)` has no case and the TUI drops `Steered`. Remove the variant
  (or populate it from the canonical work).
- TUI hub forwarding drops event kinds and sub-agent events:
  `App::forward_agent_event_to_hub` maps only text/reasoning/tools/notice/usage
  and drops `Steered`, `PeerDelivered`, `PeerRelayed`, `TodoUpdated` and
  `TurnDone` (`History` is mid-turn durability metadata, not a transcript
  entry); `Usage` drops `decode_ms`, cache tokens, `reasoning_tokens`,
  `cost_partial` and `rate_limits`; sub-agent events never reach the hub because
  only the main pane forwards. A tool call moved to the background by Ctrl+Enter
  settles through a `ToolEnd` recorded only on the registry and jsonl
  (`AgentRegistry::record_parked_tool_end`), never forwarded, so its hub card
  never settles. The durable JSONL holds only the agent-event fold, not frontend
  display chrome (`Header`, `Stats`, `Diff`, frontend notices).

**What it takes:** one shared transcript-event stage that every consumer reads,
then one canonical serde event (`Record` = event + framing; `HubEvent` and
`event_json` embed it); forward the missing kinds and sub-agent events at one
choke point and settle parked `ToolEnd`s to the hub. Plan 24 Slice 2; plan 21
Slices 3-6 for hub parity.

**Evidence:** `crates/hrdr-agent/src/transcript_log.rs`,
`crates/hrdr-agent/src/registry/record.rs`,
`crates/hrdr-agent/src/hub/protocol.rs`, `crates/hrdr-agent/web/hub/src`.
