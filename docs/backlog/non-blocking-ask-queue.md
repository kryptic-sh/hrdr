# `ask` question queue: hub view, persistence and status

2027-01-01

`ask` now queues a question (`question#N`) and returns at once, so the turn
carries on; the answer reaches the asking agent later as a user message naming
the question, and the TUI question page (`crates/hrdr-tui/src/app/ask.rs`) is
the front of the open queue, answerable at any time, whether or not a turn is in
flight. Guardrail approvals and ACP provider permissions still block the tool
call that needs them. What is still open about the queue:

- **Hub PWA queue view.** The hub protocol carries one open prompt
  (`HubEvent::AskPrompt`, `HubCommand::AskReply`) and no list of the open queue,
  so a user on the hub answers one question at a time and cannot see how many
  are waiting. It would take the queue in the hub protocol — the page's
  `· N open` count already reads live from `App::pending_asks` — and a queue
  view in the PWA.
- **A status on each queue entry.** An ask is open until the host emits
  `SessionEventBody::AskClosed`; the entry carries no answered or dismissed
  state, so nothing can show, recount or report a question that was settled.
- **Persistence and resume.** Open questions live in the host's memory only: a
  resumed session neither restores them nor tells the model its questions were
  dismissed. It would take persisting `PendingAsk` with the session and
  restoring it at resume, or reporting the open ones dismissed.
