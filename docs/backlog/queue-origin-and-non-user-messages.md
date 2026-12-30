# Message queue: track user origin and keep non-user messages across cancel

Raised 2026-12-31 (owner).

**Open:** the message queue does not distinguish user-originated entries from
tool results and messages from other sessions, and cancelling a turn drops
queued peer/session messages (and can lose other non-user entries). The owner
wants a status/field on queued messages that records whether they came from the
user, and a special non-user type for tool results and cross-session messages
that is always sent when the next turn starts so those entries stay queued and
survive cancellation. This keeps the message seam reliable; senders of accepted
peer messages were already told they were accepted.

**What it takes:** add the origin/user-vs-non-user distinction to the queue
entry type (`hrdr_agent::Envelope`/`Origin`, `Mailbox`, `InputQueue`), classify
tool results and peer/session messages as the special always-delivered kind, and
make cancellation (`App::cancel_model_turn` / `Mailbox::drain_all`,
`registry.drain_pending`, hub cancel) preserve them instead of reporting
"Discarded N queued peer messages". Cover cancel, `/clear`, hub cancel and
next-turn start in tests; see [input-queue](input-queue.md) for the wider
queue/ordering plan.
