# 01 — One messaging seam

Status: **investigation — Step 1 code trace complete** (started 2026-12-02;
traced 2026-12-08). Nothing implemented yet; waiting on owner sign-off for the
remaining open design questions below before writing Step 2's design note.

## What is wanted

One messaging seam that both kinds of conversation use, with the transport as
the only difference:

- **In process** — the main (orchestrating) agent and a sub-agent it started. No
  OS pipe, no network.
- **Cross agent** — two sessions on the same machine, over the existing
  `local_ipc` transport.

The same capabilities on both sides: a child can be asked something while it
works and can ask the main agent something back, and sessions keep the identity,
discovery, wake and provenance they have today. The session transport is a
transport, not the layer that owns messaging.

## What exists today (verified 2026-12-08)

- **Shared at the last hop only.** `Steer` (`crates/hrdr-agent/src/events.rs`:
  `sent`, `display`, `attachments`, `peer: Option<PeerIdentity>`) is the value
  every queued delivery ends in. `Messaging::dequeue` returns `Option<Steer>`
  (`crates/hrdr-agent/src/messaging/mod.rs`), and both the main agent and every
  sub-agent drain a `SteeringQueue` (`AgentEntry.steering` in
  `crates/hrdr-agent/src/registry.rs`) through `Agent::run` and
  `Agent::drain_steering` (`crates/hrdr-agent/src/turn_loop.rs`,
  `crates/hrdr-agent/src/turn_state.rs`).
- **Session layer** (`crates/hrdr-agent/src/messaging/`,
  `crates/hrdr-tools/src/local_ipc/`, `crates/hrdr-tui/src/app/messaging.rs`,
  `crates/hrdr-tui/src/app/messaging_tools.rs`,
  `apps/hrdr/src/headless_messaging.rs`): identity and registration
  (`Messaging::{start, refresh, descriptor}`), discovery (`discover`,
  `discover_detailed`), same-user local IPC (`UserDirectory`, `Listener`,
  `Registration`, `Connection`), bounded inbox, `wait`/`arrival`, `close`,
  headless turn-draining (`HeadlessMessaging`), and the `sessions` /
  `message_session` tools on the interactive main agent only.
- **Sub-agent layer** (`crates/hrdr-agent/src/delegation.rs`,
  `crates/hrdr-agent/src/registry.rs`, `crates/hrdr-agent/src/turn_state.rs`):
  every `task` runs detached (`spawn_background`); the parent steers it by task
  id (`SteerTool` / `task_steer` → `AgentRegistry::send_prompt`); the child has
  no `PeerIdentity`, no messaging tools, and no way to address the parent or
  siblings while running. Its completion report is delivered by
  `Agent::drain_background` via `BackgroundTask` (`MessageOrigin::Tool`), not as
  a message on a channel.
- **Provenance** is a concern the session layer already solves (`PeerIdentity`,
  `PeerMessage::framed`, `AgentEvent::PeerDelivered`, `MessageOrigin::Peer`);
  the sub-agent steering path carries none (`peer: None`,
  `MessageOrigin::User`).

## Message entry and exit map

Traced end to end across the current source (2026-12-08).

### Core delivery choke point (`crates/hrdr-agent/src/`)

- **Queues & registry** (`events.rs`, `registry.rs`): `AgentRegistry` holds
  every live agent in the session (`MAIN_KEY` for the main agent,
  `AgentRegistry::next_key` for sub-agents) in
  `AgentEntry { agent, steering, events, transcript, running, done, delivered, pinned, ... }`.
  `AgentRegistry::enqueue` merges adjacent non-peer `Steer`s while keeping
  `peer.is_some()` entries separate; `AgentRegistry::take_newest_human_pending`
  skips peer entries; `AgentRegistry::pending` formats queued peers with
  `pending_display` → `PeerIdentity::presentation`. `AgentRegistry::start_turn`
  runs `Agent::run` and records every emitted `AgentEvent` through
  `AgentRegistry::record`.
- **Turn intake & provenance split** (`turn_loop.rs`, `turn_state.rs`,
  `peer.rs`, `crates/hrdr-llm/src/types.rs`): `Agent::run` pops the turn opener
  from `SteeringQueue` and passes it to
  `Agent::deliver_user_message(..., opening = true, ...)`, then before each
  subsequent round calls `Agent::drain_steering` (`opening = false`) and
  `Agent::drain_background`.
  - **Peer branch** (`msg.peer == Some(PeerIdentity)`): bypasses `user_prompt`
    hooks and `hrdr_tools::memory::recall`; frames the body with
    `PeerMessage::framed` (`PeerIdentity::header` + `hrdr_tools::wrap_untrusted`
    with control/bidi escaping via `safe_text`); emits
    `AgentEvent::PeerDelivered { sender, text }`; appends to history via
    `Agent::push_user_message(..., MessageOrigin::Peer)`.
  - **Human / sub-agent steer branch** (`msg.peer == None`): runs `user_prompt`
    hooks and `hrdr_tools::memory::recall` on `opening == true`; emits
    `AgentEvent::Steered(msg.display)`; appends via
    `Agent::push_user_message_with(..., MessageOrigin::User, msg.attachments)`.

### Interactive TUI main agent (`crates/hrdr-tui/src/`)

- **User input** (`app.rs`): enters `App::submit_input` →
  `App::submit_input_routed`. On the main pane, busy turns
  (`running() || compacting()`) build a `Steer` via `App::steer_for_main` and
  push via `AgentRegistry::enqueue(MAIN_KEY, steer)`; idle turns call
  `App::spawn_turn` (reserves session id, enqueues opener, calls
  `App::launch_turn` → `AgentRegistry::start_turn`). Any steers still queued
  when a turn ends relaunch in `App::on_turn_msg` on `TurnMsg::Done` via
  `App::launch_turn`.
- **Cross-session peer messages — incoming**
  (`crates/hrdr-tools/src/local_ipc/{mod,registration,transport}.rs`,
  `crates/hrdr-agent/src/messaging/{mod,protocol}.rs`,
  `crates/hrdr-tui/src/app/messaging.rs`, `crates/hrdr-tui/src/tui.rs`):
  - **Transport & admission**: `Messaging::start` binds `Listener` in
    `UserDirectory`, publishes `Registration` (`SessionDescriptor`), and runs
    `serve` → `receive` → `answer`. On `Payload::Message { sender, text }`,
    `answer` checks `request.receiver` against the active `SessionDescriptor`,
    enforces `MAX_MESSAGE_BYTES`, authenticates `sender` against
    `UserDirectory::list_candidates` and `connection.peer_pid()`, stamps
    `PeerIdentity { session_id, session_name, cwd, agent: "main" }`, pushes
    `PeerMessage` onto the bounded `State.inbox` (`MAX_INBOX_MESSAGES`,
    `MAX_INBOX_BYTES`), wakes `Shared.notify`, and writes
    `Reply { version, status: SendStatus::Accepted }`.
  - **Lifecycle & wake**: `run_loop` (`tui.rs`) calls `App::sync_messaging`
    (registers under `provisional_session_id` `new-<pid>`, renames in place via
    `Messaging::refresh` on id/name/cwd updates, rotates via
    `App::close_messaging` on session replacement, retries failures on
    `TurnMsg::MessagingRetry`). `App::on_messaging_started` spawns
    `App::forward_arrivals`, which awaits `Messaging::arrival` and posts
    `TurnMsg::PeerReady` to wake the idle event loop.
  - **Delivery & close**: `run_loop` calls `App::maybe_deliver_peer`, which
    skips delivery while quitting, compacting, or running a `!command`, keeps at
    most one peer message on `MAIN_KEY`'s steering queue
    (`AgentRegistry::has_pending_peer`), pops one `Steer::peer` via
    `Messaging::dequeue`, reserves a session id when idle, enqueues via
    `AgentRegistry::enqueue(MAIN_KEY, steer)`, and wakes an idle agent with
    `App::launch_turn`. `App::close_messaging` and `App::shutdown_messaging`
    call `Messaging::close` and report dropped inbox counts (plus
    `AgentRegistry::pending_peers(MAIN_KEY)` on exit).
- **Cross-session peer messages — outgoing** (`app/messaging.rs`,
  `app/messaging_tools.rs`, `crates/hrdr-agent/src/messaging/mod.rs`):
  - `MessagingState::register_tools` attaches `SessionsTool` (`sessions`) and
    `MessageSessionTool` (`message_session`) to the interactive main agent only,
    backed by `MessagingView` (`watch::Receiver<Option<Arc<Messaging>>>`).
  - `SessionsTool::execute` calls `Messaging::discover_detailed` (bounded
    `exchange(..., Payload::Probe)` probes) and wraps the JSON output with
    `hrdr_tools::wrap_untrusted`.
  - `MessageSessionTool::execute` re-discovers via
    `Messaging::discover_detailed`, resolves `(session_id, cwd)` through
    `resolve_target` (keeping `EndpointId` internal), and calls
    `Messaging::send` → `exchange(..., Payload::Message { sender, text })`,
    returning `SendStatus` (`accepted`, `queue_full`, `session_changed`,
    `unavailable`).
- **Sub-agent background results — child → main**
  (`crates/hrdr-agent/src/delegation.rs`, `crates/hrdr-agent/src/turn_state.rs`,
  `crates/hrdr-tui/src/app.rs`, `crates/hrdr-tui/src/tui.rs`):
  - `spawn_background` records completion directly onto the shared
    `hrdr_tools::BackgroundTask` row in `ToolContext::background_tasks`
    (`done = true`, `result = Some(final_result)`) and sets
    `running = false, done = true` on `AgentEntry`.
  - When idle, `run_loop` calls `App::maybe_deliver_background`, which checks
    for any `done && !delivered && !cancelled` row and calls `App::launch_turn`
    (opener-less).
  - Inside `Agent::run` (on idle wake or before the next round of a busy turn),
    `Agent::drain_background` marks finished rows delivered, prunes
    delivered/cancelled rows, marks matching `AgentEntry.delivered = true`,
    emits `AgentEvent::Notice`, and injects the report (with
    `hrdr_tools::watch_dependents_note` and `BACKGROUND_ARRIVAL_REMINDER`) via
    `Agent::push_user_message(..., MessageOrigin::Tool)`.
- **Sub-agent steering — user / main → child** (`crates/hrdr-tui/src/app.rs`,
  `crates/hrdr-agent/src/delegation.rs`, `crates/hrdr-agent/src/registry.rs`):
  - **User pane**: `App::submit_input_routed` → `App::send_to_subagent` builds a
    `Steer` via `hrdr_app::prepare_outgoing_relayed` and calls
    `AgentRegistry::send_prompt(key, steer)`.
  - **Main agent tool**: `SteerTool` (`task_steer`) looks up `bg_id` in
    `AgentRegistry`, reads/validates `attachments` via `attachments_arg`, builds
    `Steer::plain(prompt).with_labelled_attachments(attachments)`
    (`peer: None`), and calls `AgentRegistry::send_prompt(key, message)`.

### Headless `hrdr run` main agent (`apps/hrdr/src/`)

- **Registration & admission** (`headless_messaging.rs`, `main.rs`):
  `run_headless` creates a standalone `SteeringQueue`, enqueues the CLI prompt
  (`outgoing.into_steer`), and calls `HeadlessMessaging::start`, which starts
  `Messaging::start` under `run-<pid>` and spawns an arrival forwarder awaiting
  `Messaging::arrival` and calling `feed` (dequeues at most one peer message at
  a time onto `SteeringQueue` whenever no peer message is already queued).
- **Receive-only & turn draining**: `run_headless` does not register
  `SessionsTool` or `MessageSessionTool`. After the prompt's `Agent::run`
  finishes, it loops on `HeadlessMessaging::next_turn`, which calls
  `Messaging::close` to stop admitting new peers and calls `feed` to run each
  already-accepted peer message as a follow-up `Agent::run` turn until the inbox
  drains. `HeadlessMessaging::finish` reports any remaining undelivered count if
  a turn errored; `event_json` serializes `AgentEvent::PeerDelivered` with
  sender provenance under `--json`.

### Sub-agents (`crates/hrdr-agent/src/`)

- **Lifecycle & turn loop** (`delegation.rs`, `registry.rs`): every delegated
  task spawns detached via `spawn_background`, registers an `AgentEntry`
  (`bg_id: Some(id)`) and a `BackgroundTask` (`BackgroundKind::Task`) via
  `register_background_task`, enqueues its opening `Steer` on
  `AgentEntry.steering`, and loops `sub.run(steering, ...)` until
  `AgentRegistry::continue_or_finish(live_key)` sees an empty queue under the
  registry lock (atomically preventing a late steer from being lost).
- **Incoming** (`registry.rs`, `turn_state.rs`): `AgentRegistry::send_prompt`
  appends to `AgentEntry.steering` only while `running == true`
  (`PromptDelivery::Steered`) and refuses once finished
  (`PromptDelivery::Declined`); `sub.run` drains the queue via
  `Agent::drain_steering` as `MessageOrigin::User` (`peer: None`), carrying no
  provenance to distinguish parent `task_steer` from a human typing in the
  sub-agent's pane.
- **Outgoing**: no mid-run outgoing channel exists. A sub-agent has no
  `Messaging` handle, no `PeerIdentity` / addressable child id on the session
  layer, and neither `sessions` nor `message_session`; its only output to the
  parent is its final report written into `BackgroundTask.result` at completion
  and folded in by `Agent::drain_background`.

## Design questions to settle

1. **The seam's shape.** A channel/envelope abstraction with an addressable
   endpoint (`send`, `receive`/dequeue, wake), with transports behind it rather
   than baked in: in-process (keyed by a task/session handle), local IPC, framed
   TCP under Noise IK, and an SSH-exec path. **Decided 2026-12-03:** the first
   remote transport is a custom framed TCP protocol; HTTP is a later transport
   and must fit the same seam without changing the envelope. Still open: which
   layer owns the queue — the channel, or the agent run loop as today?
2. **Identity and authentication.** A sub-agent needs an address and a
   provenance marker the parent (and, if policy allows, other sessions) can see.
   **Decided 2026-12-03:** a child is addressable by the other sub-agents in its
   own session, so they coordinate directly instead of through the main agent;
   the main agent sees every such exchange and can intervene. The session is a
   group chat, and identity is a three-level chain: the install (machine) key is
   the peer-pinned anchor, it certifies each session key, and the session key
   certifies a short-lived key for each sub-agent (expiring with its task). The
   main signs with the session key. The envelope names the sender — session id,
   agent id (`main` or the sub-agent's task id), machine and key fingerprint —
   plus the recipient, so it cannot be re-aimed; a sub-agent's message carries
   its certificate. A receiver verifies machine key → session certificate →
   agent certificate → message signature, and checks the certificate's agent id
   against `from.agent`. The sender is still stamped by the runtime, never taken
   from a model-supplied `from` field: the certificate proves that identity to a
   peer, and the runtime is what keeps the model from choosing it. In-process
   the certificate buys nothing (the process can read any sibling's key); across
   a process or machine boundary it is what makes the agent id meaningful.
   **Decided 2026-12-03** (in [03](03-remote-messaging.md) and
   `docs/backlog.md`): the install key lives in a `0600` file in the config
   directory (no OS keystore), and a changed fingerprint refuses by default — an
   explicit re-pair showing the old and new fingerprints is the only way
   through. Still open: whether a child is also reachable through discovery
   outside its session.
3. **Replies.** **Decided 2026-12-03:** messages are SMS/email-shaped, not RPC.
   A send reports that it was sent (`accepted` today) and nothing more — no read
   receipt, no blocking ask, no wait for an answer. A reply is just another
   message, delivered at the receiver's next round through the same steering
   drain; the child keeps working after sending, and the parent answers without
   cancelling the child's work. Also settled: what a send that cannot be
   delivered says synchronously (decided in [03](03-remote-messaging.md): a
   durable outbox, a 10 s wait, then "queued, peer offline"), and how an
   undelivered message is reported on exit/rotation (the session layer already
   reports those).
4. **Capabilities.** **Decided 2026-12-03:** every agent gets the same peer chat
   interface as a main session (`sessions` / `message_session`); a sub-agent's
   access is off by default and the main agent (or an orchestrator) grants it
   when it helps the work. The session is a group chat: main ↔ sub-agent traffic
   is visible to the session, a granted child DMs another sub-agent directly
   (and, once remote messaging exists, a peer in another session or on another
   machine), and the main agent reads those DMs and can intervene or send
   guidance. Still open: how the grant is represented and revoked, how the main
   agent's copy of a child-to-child exchange is surfaced (message, notice or
   transcript entry), whether a child sees another's DM to the main agent, and
   what all of that does to the per-repo sub-agent caps and to provenance.
5. **Delivery guarantees.** Ordering, one message at a time on a busy agent,
   undelivered messages on rotation/exit, wake of an idle runtime — the session
   layer's rules, and whether the in-process transport inherits them unchanged.
6. **The existing seams to keep.** `task_steer` (parent → child) and
   `drain_background` (child result → parent) must keep working or be expressed
   as the new seam; decide which, and migrate rather than duplicate.

## Order of work

1. **Investigation (code trace complete 2026-12-08; awaiting owner sign-off).**
   Both messaging layers are traced end to end in
   [Message entry and exit map](#message-entry-and-exit-map) above. Remaining
   owner decisions to settle before Step 2's design note:
   - **Q1 (queue ownership):** whether the channel owns the inbox/steering queue
     or the agent run loop keeps owning `SteeringQueue` as today.
   - **Q2 (cross-session child discovery):** whether a sub-agent is also
     reachable through discovery outside its own session.
   - **Q4 (capabilities & visibility):** how a sub-agent's messaging grant is
     represented and revoked; how the main agent's copy of a child-to-child DM
     is surfaced (message, notice, or transcript entry); whether a child sees
     another child's DM to the main agent; and what that means for per-repo
     sub-agent caps and provenance.
   - **Q5 (in-process delivery rules):** whether the in-process transport
     inherits the session layer's delivery guarantees unchanged (ordering, one
     message at a time on a busy agent, undelivered reporting on rotation/exit,
     wake of an idle runtime).
   - **Q6 (existing seams):** whether `task_steer` (parent → child) and
     `drain_background` (child result → parent) stay as-is or migrate onto the
     new seam.
2. Design note in this file: the seam's types and the two transports.
3. Implement the seam with the in-process transport first (parent ↔ child), then
   move the IPC transport behind it without changing its behaviour.
4. Tests: a child asking the parent and being answered; a session and a
   sub-agent exchanging through the same code path; the IPC suite unchanged.
