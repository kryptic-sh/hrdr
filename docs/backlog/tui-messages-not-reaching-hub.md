# Messages sent in the TUI do not reach the hub

_2026-12-31; re-reported 2027-01-01 (still present on hub `1215589`)_

Owner report: messages sent from the TUI (the local session) are not reaching
the hub, seen after updating to latest main and updating the crusty.page hub.
Messages sent from the hub appear only via the PWA's local optimistic item; on a
page refresh **all** user messages disappear, including hub-sent ones.

## What is open

- Make every user prompt emitted as a stored `HubEvent::UserMessage` by the TUI
  side (a prompt sent in the TUI, a prompt forwarded from the hub, and
  queued/steered user prompts — user-origin only, not peer/system notices). The
  existing `AgentEvent::Steered` delivery point already feeds the TUI's own user
  entry; map it (or the send path) to the hub client without duplicates.
- Render `HubEvent::UserMessage` in the PWA transcript as a normal user item and
  dedupe against the optimistic item added by `sendPrompt`, so hub-sent prompts
  appear once live and still appear after refresh/reconnect from hub replay.
- Add tests at the TUI hub-forwarding layer, PWA rendering/E2E (live and
  replayed/refresh user messages, de-duplication on hub send) and hub
  server/stream replay if needed.
- Reproduce with a local hub or the updated hub: connect a TUI session, send a
  prompt from TUI and from the hub, refresh the PWA, and check the hub session
  stream/PWA and hub logs for both fresh and resumed sessions.

## Evidence

- TUI `App::forward_agent_event_to_hub` (`crates/hrdr-tui/src/app/hub.rs`)
  forwards only `Text`, `Reasoning`, tool events, `Notice` and `Usage`, and
  returns early for `Steered`, `PeerDelivered`, `PeerRelayed`, `TodoUpdated` and
  `TurnDone`; there is no user-prompt event from `send_main_ex`/host submit to
  the hub client.
- The PWA `renderHubEvent` (`crates/hrdr-agent/web/hub/src/App.svelte`) handles
  `turn_start`, deltas, tool events, `notice`, `status_update`, `ask_prompt`,
  `turn_end` and `usage` — no `user_message` case, although
  `HubEvent::UserMessage` exists in `crates/hrdr-agent/src/hub/protocol.rs`.
- Hub-sent prompts appear only through the optimistic `type: "user"` item added
  in `sendPrompt`; nothing in the hub stream replay carries user prompts, so a
  refresh drops every user message.
- Reported 2026-12-31 on latest main (`32e4eb2` at the time) against the updated
  `crusty.page` hub; re-reported 2027-01-01 on main / hub `1215589` with the
  refresh symptom.
