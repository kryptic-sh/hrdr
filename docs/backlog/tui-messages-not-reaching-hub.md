# Messages sent in the TUI do not reach the hub

_2026-12-31_

Owner report: messages sent from the TUI (the local session) are not reaching
the hub, seen after updating to latest main and updating the crusty.page hub.

## What is open

- Reproduce with a local hub or the updated hub: connect a TUI session, send a
  prompt, and check the hub session stream/PWA and hub logs.
- Trace where the message is dropped: TUI send path, `SessionCommand::Submit`
  through the session host/seam, hub client/outbox, node registration, or hub
  server stream/SSE. Check whether only user prompts are affected or peer/tool
  messages too, and whether it happens on both fresh and resumed sessions.
- Add a regression test at the failing layer and fix the cause; update hub/seam
  docs if the contract is clarified.

## Evidence

Reported 2026-12-31 on latest main (`32e4eb2` at the time) against the updated
`crusty.page` hub (`0.39.0`); no logs captured yet.
