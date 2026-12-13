# 01 — One messaging seam

Status: **implementation: slices 1–5 landed, slice 6 open** (started 2026-12-02;
code trace 2026-12-08; Step 2 design note 2026-12-13; `local_ipc` behind the
seam 2026-12-13). The five open questions below are answered with
recommendations in [Design note (Step 2)](#design-note-step-2), and
implementation proceeds on those answers unless the owner says otherwise.

Order: this first, then
[03 — Peer messaging across machines](03-remote-messaging.md), then
[10 — Messaging across harnesses](10-cross-harness-messaging.md).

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

## Design note (Step 2)

Drafted 2026-12-13. Each open question from the section above gets an answer
with its reason; the types follow. This is the shape the implementation slices
build, so a mistake here is cheap now and expensive later.

### The idea

A **channel** is an address plus a **mailbox**. The mailbox _is_ the queue:
bounded, ordered, policy-aware. A **transport** only moves an envelope between
addresses — it never queues and never applies policy. Every hop in the system —
parent → child, session → session, and later machine → machine — is a send on a
mailbox, carried by whichever transport reaches it.

### Types

```rust
// crates/hrdr-agent/src/seam.rs
pub enum AgentId { Main, Task(u64) }

/// Where a message comes from — the single home for provenance.
pub enum Origin {
    User,
    Peer(PeerIdentity),   // verified sender; framed and never user-processed
    Tool(u64),            // a background task's report
    System,               // goal/TODO nudges and wrap-up prompts; the text is the body
}

pub struct Envelope { from: Origin, body: Steer }

pub struct Mailbox { /* bounded deque + Notify + closed flag */ }

impl Mailbox {
    pub fn send(&self, envelope: Envelope) -> SendStatus;
    pub fn try_recv(&self) -> Option<Envelope>;
    pub async fn recv(&self) -> Option<Envelope>;   // wakes an idle run
    pub fn close(&self);
}

pub trait Transport: Send + Sync {
    fn deliver(&self, to: &Address, envelope: Envelope) -> impl Future<Output = io::Result<SendStatus>> + Send;
}
```

`SendStatus` is the existing wire enum, reused: `Accepted`, `QueueFull`,
`SessionChanged`, `Unavailable`. `Origin` is the only carrier of provenance;
`MessageOrigin` is derived from it when the message is appended to history,
which keeps the session file's origin names unchanged.

### Answers

**Q1 — queue ownership: the mailbox owns it.** Policy is identical on both
transports: bounds, FIFO ordering, peer entries never merged. Today that policy
exists twice — in the registry (`AgentRegistry::enqueue` merging adjacent
non-peer `Steer`s, `take_newest_human_pending` skipping peers) and in the IPC
layer (`messaging::State.inbox` with `MAX_INBOX_MESSAGES` / `MAX_INBOX_BYTES`,
plus the TUI hand-off in `App::maybe_deliver_peer`). One queue type is what
makes this one seam. The run loop keeps driving it: `Agent::run(steering)`
becomes `Agent::run(mailbox)`, and `drain_steering` becomes a `try_recv` loop
that takes **all** queued messages: they are delivered at the run loop's next
drain, and the mailbox bound is what limits what waits. `SendStatus::QueueFull`
then means the mailbox is full, on every transport.

**Amended 2026-12-13:** "one message at a time on a busy agent" was the second
inbox's artefact — it staggered the hand-off from the IPC inbox to the steering
queue — not a delivery rule. The stagger went with the second queue, and every
other origin already batched.

**Q2 — cross-session child discovery: no.** `sessions` lists sessions. A child's
address is handed out inside its own session by the registry, which is exactly
what the 2026-12-03 group-chat decision grants: siblings in one session can
address each other. Exposing children in discovery would make them cross-session
peers, which the task-scoped certificate of [03](03-remote-messaging.md) does
not cover.

**Q4 — capability and visibility: a flag on the entry, a notice in the
transcript.** `AgentEntry.peer_access: bool`, default `false`, granted by the
main agent through one tool that names the scope (same session for now; remote
later), and dropped when the task ends. A child → child message is delivered to
both mailboxes and recorded once in the session transcript as
`AgentEvent::PeerRelayed` — a notice, not an injected message, so it cannot
steer the main agent's turn. That satisfies "the main agent sees every such
exchange and can intervene" without a second delivery path. A child never sees
another child's DM: mailboxes are addressed, not broadcast.

**Q5 — in-process delivery rules: inherited, minus the stagger.** Same bounds,
same FIFO order, same wake of an idle agent, same report of undelivered messages
on rotation and exit. They live in `Mailbox` once, and the in-process transport
differs only in how the envelope reaches it.

**Amended 2026-12-13:** "one message at a time on a busy agent" was the second
inbox's rule, not a delivery rule. All queued messages are delivered at the run
loop's next drain; the mailbox bound is what limits what waits.

**Q6 — the existing seams: migrate both.** `task_steer` becomes a `send` on the
child's mailbox (`Origin::User` — the main agent acts for the user, as
`MessageOrigin::User`'s own doc says), which is the same call a sibling's
message makes. `drain_background` keeps the `BackgroundTask` row, because it is
UI state the pane and the panel read, but its _delivery_ becomes a seam message
with `Origin::Tool` instead of a direct push into history.

### The two transports

- **In process** — the registry holds each agent's `Arc<Mailbox>`; `deliver`
  looks the address up and calls `send`. No bytes, no wake path beyond
  `Mailbox::recv`.
- **Local** — `Messaging` becomes a `Transport` plus a receiver that pushes
  accepted messages into the session's main mailbox. `messaging::State.inbox`
  and its bounds move into `Mailbox`; `Messaging::dequeue`,
  `AgentRegistry::has_pending_peer` and `App::maybe_deliver_peer`'s hand-off all
  go away, because the loop now just drains the mailbox.
- **Remote** — [03](03-remote-messaging.md)'s TCP + envelope is a third
  `Transport` with nothing above it changing. That it drops in without touching
  `Mailbox`, `Envelope` or the run loop is the test of this design.

### Recorded (2026-12-13): the shared byte budget

`MAX_INBOX_BYTES` counts a message as `sent.len() + display.len()`, and a peer
message is no exception: its text is both fields, so a 64 KiB wire frame costs
128 KiB and eight queued frames fill the 1 MiB bound. That budget is now the
same one the user's own input spends, so a peer flood can make a typed message
be refused — visibly, with the text and attachments handed back to the composer.
Counting a peer body once instead is a later, deliberate change if it turns out
to be wanted; it is not part of this migration.

### Migration slices

1. `seam.rs`: `Address`, `AgentId`, `Origin`, `Envelope`, `Mailbox`,
   `Transport`, the in-process transport. Unit tests for the bounds, ordering,
   the merge policy, and close.
2. Move sub-agent steering and `task_steer` onto it: the registry holds
   `Arc<Mailbox>` per entry, `Agent::run` takes the mailbox, `SteeringQueue` is
   removed.
3. Make `Origin` the only carrier of provenance: delete `Steer::peer` and
   `Envelope::from_steer`, store an envelope's origin as given, and route
   `Agent::deliver_user_message` on it.
4. Move `drain_background`'s delivery onto it, leaving the `BackgroundTask` row
   alone.
5. Move inbound `local_ipc` delivery onto `Mailbox`: `Messaging::start` takes
   the session's `Arc<Mailbox>` and pushes accepted peer messages directly onto
   it, the state inbox and the TUI hand-off are deleted, and
   `maybe_deliver_peer` only wakes an idle agent (a `Transport` impl for
   `Messaging` is not part of slice 5).
6. Tests: a child asks the parent and is answered; a session and a sub-agent
   exchange through the same path; the whole `local_ipc` suite unchanged.

Each slice lands with its `[Unreleased]` changelog entry, and any deferred
finding in the backlog.

Slice 1 landed on 2026-12-13: `crates/hrdr-agent/src/seam.rs` adds `Address`,
`AgentId`, `Origin`, `Envelope`, `Mailbox`, `Transport` and `InProcess`. Nothing
uses it yet.

Slice 2 landed on 2026-12-13: `SteeringQueue` is gone — `Mailbox` is held per
entry by `AgentRegistry` and threaded through `Agent::run`/`drain_steering`,
delegation, the TUI and headless, and a refused send is reported back
(`QueueFull`, or `PromptDelivery::TooLarge` on `Envelope::len_bytes`) instead of
dropped. Still open: slices 3–6 — `Origin` as the only provenance, tool reports
onto the seam, `local_ipc` behind it, and the cross-transport tests.

Slice 3 landed on 2026-12-13: `Origin` is the only carrier of provenance —
`Steer::peer`, `Steer::peer(PeerMessage)` and `Envelope::from_steer` are
deleted, `Mailbox::send`'s two-way fold is gone and it stores an envelope's
origin as given, and `Envelope::user`/`Envelope::peer` replace the bridge.
`Agent::deliver_user_message` takes the envelope and routes on its origin, and
`Messaging::dequeue` hands back the `PeerMessage` for its caller to wrap. Still
open: `local_ipc` behind the seam, and the cross-transport tests.

Slice 4 landed on 2026-12-13: `Agent::drain_background` delivers its report as
an `Origin::Tool` envelope through `Agent::deliver_user_message`, whose tool arm
records `MessageOrigin::Tool` with no `user_prompt` hook, no memory recall and
no `Steered` — context, not a turn. The merge rule narrowed with it: only two
`Origin::User` envelopes merge, because the merge exists to join one user's
burst of lines into one turn, and anything else is a distinct event that must
keep its own provenance. Still open: `local_ipc` behind the seam, and the
cross-transport tests.

Slice 5 landed on 2026-12-13: `local_ipc` is behind the seam. `Messaging::start`
takes the session's `Arc<Mailbox>` and delivers an authenticated message
straight onto it as `Envelope::peer`, so the wire's `SendStatus` is the
mailbox's and the IPC layer's `State.inbox`, its byte accounting,
`Messaging::dequeue`, `Messaging::wait` and `AgentRegistry::has_pending_peer`
are gone. The TUI's hand-off is a mailbox drain: `maybe_deliver_peer` only wakes
an idle agent, and a running turn drains the queue itself. Headless's `feed` hop
is gone; rotation takes a replaced session's peer messages off the shared
mailbox and reports them; `/clear` reports what it discards, and a quit counts
each peer once. Still open: slice 6, the cross-transport tests.

## Order of work

1. **Investigation — done** (code trace 2026-12-08). Both messaging layers are
   traced end to end in
   [Message entry and exit map](#message-entry-and-exit-map) above. The five
   open decisions are answered in [Design note (Step 2)](#design-note-step-2):
   - **Q1 (queue ownership):** answered _the mailbox owns it_.
   - **Q2 (cross-session child discovery):** answered _no_.
   - **Q4 (capabilities & visibility):** answered _a `peer_access` flag, and a
     transcript notice for child-to-child traffic_.
   - **Q5 (in-process delivery rules):** answered _inherited, minus the
     staggered hand-off the second inbox made_; queued messages are delivered in
     a batch at the run loop's next drain.
   - **Q6 (existing seams):** answered _migrate both onto the seam_.
2. **Design note — done** (2026-12-13): the seam's types and the two transports,
   in [Design note (Step 2)](#design-note-step-2).
3. **Implement, in the six slices the migration list gives** — in-process
   transport and the mailbox first (parent ↔ child), then `task_steer`, then
   `Origin` as the only provenance, then `drain_background`'s delivery, then the
   IPC transport behind it with its behaviour unchanged, and the cross-transport
   tests.
4. **Tests:** a child asking the parent and being answered; a session and a
   sub-agent exchanging through the same code path; the IPC suite unchanged.
