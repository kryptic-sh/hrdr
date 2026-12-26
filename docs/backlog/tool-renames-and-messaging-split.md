# Tool renames and splitting messaging tools by destination

Raised 2026-12-21 (owner decisions).

**Open:** rename the delegation tools and split the messaging tools by
destination:

- `agent` becomes `agent_spawn`; `agent_usage` (today the provider cards) is
  replaced by `usage {}`, given to every agent, reporting the calling agent's
  own figures (tokens, own cost, context fill, model) plus the card for the
  provider it runs on, and `agent_usage {id}` (id required, main agent only)
  reporting the same for that sub-agent. Both collect on demand like `/usage`,
  only that agent's provider's card: reuse a fresh card, same timeout, error on
  failed fetch, never "nothing collected" before a refresh or in headless
  `hrdr run`. No aliases; the CHANGELOG Breaking entry names each rename, since
  custom agent profiles listing an old name fail closed. `models` stays one tool
  (its `mode` values are filters, not verbs).
- Split `session_message` by destination into `agent_message {id}` (an agent in
  this session — a sub-agent passes `main` or a sibling's id),
  `session_message {session_id | cwd}` (another local session; same name,
  narrowed fields) and `peer_message {peer, session_id?}` (a paired machine),
  each also taking `message` and `attachments`. `session_list` then lists local
  sessions only (no `peers`, no `siblings`); a new `peer_list` lists paired
  peers and their sessions, and a new `agent_list` lists in-session agents (a
  sub-agent's siblings, the main agent's sub-agents). `agent_peer_access`
  becomes `agent_sibling_access`, so `peer` only ever means a paired machine.
  The foreign-harness MCP adapter (`messaging/adapter.rs`) matches:
  `session_list`/`session_message` for local sessions,
  `peer_list`/`peer_message` for peers, no `peer` field on `session_message`.
  They map onto [messaging-router](../plan/messaging-router.md)'s destinations
  (`Destination::Agent`, `Session`, `Peer`;
  [messaging-router](../plan/messaging-router.md)).

**What it takes:** the renames, on-demand collection and split with tests;
coordinates with `unified-message-router`; detail in
`docs/usage.md#decisions-owner-2026-12-21`.

**Evidence:** `crates/hrdr-agent/src/delegation/task_tool.rs`,
`crates/hrdr-agent/src/session_tools.rs`,
`crates/hrdr-agent/src/usage_report.rs`.
