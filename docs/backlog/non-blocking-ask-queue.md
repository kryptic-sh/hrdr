# `ask` question queue: a status on each entry

2027-01-01

`ask` now queues a question (`question#N`) and returns at once, so the turn
carries on; the answer reaches the asking agent later as a user message naming
the question, and the TUI question page (`crates/hrdr-tui/src/app/ask.rs`) is
the front of the open queue, answerable at any time, whether or not a turn is in
flight. Guardrail approvals and ACP provider permissions still block the tool
call that needs them. The hub draws the same queue — `HubEvent::AskQueue`
(protocol v7) and the PWA's queue view above the composer, which answers any
open question by its request id. What is still open about the queue:

- **A status on each queue entry.** An ask is open until the host emits
  `SessionEventBody::AskClosed`; the entry carries no answered or dismissed
  state, so nothing can show, recount or report a question that was settled.
