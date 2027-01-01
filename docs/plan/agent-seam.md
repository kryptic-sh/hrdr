# One session seam

Status: **in progress** (owner, 2026-12-26). One `SessionService` /
`SessionHost` / `SessionHandle` seam serves `hrdr run`, `hrdr mcp`, `hrdr acp`,
the TUI and the hub. Translators speak their own wire protocols; none of them
owns an agent, a queue or a save writer. `hrdr mcp`
([mcp-server.md](../mcp-server.md)) and [hrdr-acp](hrdr-acp.md) (`hrdr acp`) are
the two translators; `hrdr mcp` comes first.

Slices 1–2 (2026-12-29) and 4.1 (2026-12-30) are done, and slice 3 (`hrdr mcp`)
shipped 2026-12-29 ([mcp-server.md](../mcp-server.md)). Slices 4.2–4.4 and
5.1–5.3 remain; slice 6 is [hrdr-acp](hrdr-acp.md).

## Direction

Every frontend starts, drives, watches and closes sessions through one
`SessionService` in `hrdr-agent`. The host owns the `Agent`, its `AgentHandle`,
`Mailbox`/`InputQueue`, `AgentRegistry` entries, the one host `AskQueue`,
per-agent turn tasks, the event log, persistence and startup. Clients hold
`SessionHandle`s and never reach into the agent. Nothing in the seam is called
"hub"; `hrdr hub` is a network stack and a `SessionClient`, not the session
owner.

There are no reserved or stub variants: a command, event or field enters the
seam in the slice that first uses it. hrdr is pre-1.0 and in-process callers
change with it.

A caller of `hrdr mcp` or `hrdr acp` may choose any model configured in hrdr
(`SessionSpec.model: Option<ModelRef>`); it can only narrow policy, never widen
it. `hrdr run` stays without a saved session (`Persistence::Ephemeral`) and
saves nothing; `hrdr mcp` and `hrdr acp` save theirs (`Persistence::Save`).
`SessionSpec.profile` is persisted in `SessionState` and
`SessionService::resume` re-applies a persisted profile only when narrower, so
no resume widens what a previous session narrowed (used by
[hrdr-acp](hrdr-acp.md) slice 4). `read_only` is persisted beside it from
`hrdr mcp` ([mcp-server.md](../mcp-server.md)): a resume keeps it, and may add
it but never lift it.

Two related owner decisions of 2026-12-26 stand elsewhere: the
[sub-agent limits](../agents.md#what-bounds-a-run) and
[how a sandbox flag meets a profile's mode](../sandbox.md#precedence).

`ask` goes to every attached interactive client; the first valid answer wins and
the others receive `AskClosed`. With no interactive client the host fails closed
(`AskPolicy::FailClosed`).

## What exists today

- `AgentHandle` (`crates/hrdr-agent/src/agent_handle.rs`) is a mutex with
  pending handover, not a command-in/event-out interface.
- `Agent::run`, `Mailbox`, `InputQueue` and `AgentRegistry` exist in
  `hrdr-agent`; `Session` and `SessionLock` exist in
  `crates/hrdr-agent/src/session/`, `TranscriptLog` in
  `crates/hrdr-agent/src/transcript_log.rs`. The TUI owns startup, saving,
  cancel and per-pane turns. `hrdr run` has no cancel path and saves nothing; it
  has no hub client. The TUI talks to the hub directly until slice 5.1.
- Slice 1 has one submit function over `InputQueue` inside the host
  (`SessionHost::submit`, `registry.submit_and_reserve`). It has **not** moved
  onto `MessageRouter::send` yet: [messaging-router](messaging-router.md) slice
  1 landed 2027-01-01 without an input-queue route, and moving the submit
  function onto `send` is in that plan's remaining slices (slice 2). That slice
  was never a prerequisite for slice 1, nor is
  [transcript-core](transcript-core.md)'s storage seam or any display slice.
  `Transport`/`InProcess` are unused and deleted by
  [messaging-router](messaging-router.md) slice 4.
- Event stamping and stamped `Record`s land in
  [transcript-core](transcript-core.md) before the seam's event type; the exact
  slices are listed under [Prerequisites](#prerequisites).
- `SubagentId` and `AgentRef` are defined in `hrdr-transcript`
  ([transcript-core](transcript-core.md) slice 2b) and re-exported by the seam;
  `SessionId` will live in `session_host`.

## Design

Names, with the clashes resolved: `SessionService` owns the registry of live
`SessionHost`s; `AgentHandle` stays internal to `SessionHost`; clients hold
`SessionHandle`s and speak the `SessionClient` trait (`SessionHandle` implements
it in-process; the detached owner IPC and the hub node client are later
implementations); `AgentRef { Main, Sub(SubagentId) }` gives stable identity
(`seam::AgentId` is messaging `Main | Task(u64)`, whose `task#N` does not
survive restore); `SessionId` is the persisted id; `EventCursor` is the host log
position, never a transcript `seq`;
`hrdr_transcript::Event { seq, at_ms, body }` inside `Record` is the one stamped
canonical event.

`SessionServiceConfig` holds base config and the trust decision in slice 1; the
trust decision reaches the host as a value from the frontend (a plain enum in
`hrdr-agent`, not the binary's `TrustGateMode`), applied to every session the
service starts. The client limits `max_sessions`, the total cost cap and
`linger` enter with `hrdr mcp` ([mcp-server.md](../mcp-server.md)) as
`mcp_max_sessions`, `mcp_max_cost_total` and `mcp_linger_secs`. `SessionSpec`
carries `cwd`, `model` and `Persistence` in slice 1; `name` and the narrow-only
`profile` enter with slice 2, `Narrowing` (`read_only`, `no_background`,
`no_watches`, `no_messaging`) with `hrdr mcp`
([mcp-server.md](../mcp-server.md)). `AskPolicy` is defined in slice 1 with
`FailClosed` only; slice 4.1 adds `Interactive`. `SessionPolicy` appears in
`hrdr mcp` ([mcp-server.md](../mcp-server.md)) first; callers only narrow.

Slice 1's seam has only what `hrdr run` uses:

```rust
pub use hrdr_transcript::{AgentRef, SubagentId};  // defined in transcript-core slice 2b

pub struct SessionId(String);            // persisted id format unchanged
pub struct EventCursor(u64);             // host log position; distinct from Event.seq

pub enum Persistence { Save, Ephemeral }
pub enum TrustMode { /* the trust decision, set by the frontend */ }
pub enum AskPolicy { FailClosed }

pub struct SessionSpec {
    pub cwd: PathBuf,
    pub model: Option<ModelRef>,         // must resolve in hrdr-configured providers
    pub persistence: Persistence,
}

pub enum SessionCommand {
    Submit { to: AgentRef, steer: Steer },
    Cancel { to: AgentRef, restore_queued: bool },
}

pub enum CommandAck {
    Accepted { submit: SubmitOutcome },
    Cancelled { restored: Vec<Steer> },
    Refused(SessionError),
}

pub enum SubmitOutcome { Started, Queued }

pub struct SessionEvent { pub cursor: EventCursor, pub body: SessionEventBody }
pub enum SessionEventBody {
    Record { agent: AgentRef, record: hrdr_transcript::Record },
    // Usage, History and TodoUpdated only: no Event.seq, never persisted.
    Live { agent: AgentRef, event: AgentEvent },
    TurnEnded { agent: AgentRef, outcome: TurnOutcome },
}

pub enum TurnOutcome {
    Ended(TurnEndReason),
    Cancelled,
    Failed { kind: FailureKind, message: String },
}
pub enum FailureKind { MaxCost, Config, Provider, Hook }

pub struct SessionSnapshot {
    pub id: SessionId, pub cwd: PathBuf,
    pub model: ModelRef, pub status: SessionStatus,
    pub queued: usize, pub last_turn: Option<TurnOutcome>,
    pub event_head: EventCursor, pub updated_at_ms: i64,
}

// Idle: nothing left to run. Waiting: no turn, but `on` will still report.
pub enum SessionStatus { Idle, Running { turn: u64 }, Waiting { on: Vec<String> },
    Compacting, Cancelling }

pub struct WaitOutcome { pub events: Vec<SessionEvent>, pub next: EventCursor,
    pub snapshot: SessionSnapshot, pub turn_ended: Option<TurnOutcome>,
    pub timed_out: bool, pub has_more: bool }

pub enum SessionError { Unknown, Untrusted, Refused(String), QueueFull,
    TooLarge { bytes: usize }, Config(String), Provider(String), Io(String) }

// Steer, AgentEvent, TurnEndReason and ModelRef are existing hrdr-agent types;
// TrustMode is new.
```

`SessionService::start(SessionSpec) -> SessionHandle` is the only entry point in
slice 1. `SessionHandle` has `command(SessionCommand) -> Result<CommandAck>`,
`snapshot()`, `wait(from, timeout) -> WaitOutcome`, `close()` (for an
`Ephemeral` session: cancel if running, run `SessionEnd`, return its notes) and,
for local IPC, `peer_inbox()` (the main `Mailbox`, to send to) and
`set_messaging` (the view the session tools use). The other operations enter
when their first consumer does: `shutdown`, `SessionEventBody::Closed` and
`SessionHandle::history` with slice 2; `Busy { holder }` and `Closed` errors
with slice 2 (a lock holder and a closed handle name them);
`SessionCommand::Answer` and the
`SessionEventBody::Ask`/`SessionEventBody::AskClosed` events with slice 4.1 (the
host refuses asks until then); `SessionEventBody::State` with slice 4.2;
`SessionSnapshot.subagents` with its first consumer (`SubagentSummary` with
slice 4.3, where panes first list sub-agents); every other `SessionCommand`
variant, snapshot field and client limit with the row in the table below that
first names it. `CommandAck::Cancelled` gains `discarded` when commands queue
(slice 4.3).

Slice 1: `Submit` calls the host's one submit function over `InputQueue` and
atomically reserves and launches the turn under the registry lock so `Started`
goes to one caller only; moving that submit function onto `MessageRouter::send`
is in [messaging-router](messaging-router.md) slice 2, before or after this
slice, and it has not happened yet. `Cancel` aborts, settles open tools, drains
the queue and returns restored items. Host startup builds the agent, then
connects MCP and runs `SessionStart`; the trust decision and modal stay with the
caller through `SessionServiceConfig.trust` (a `TrustMode`).

## What each frontend needs, and when

Slice numbers below are this plan's own: slice 1, 2, 3 (`hrdr mcp`, shipped; see
[mcp-server.md](../mcp-server.md)), 4.1–4.4 (TUI), 5.1–5.3 (hub), 6
([hrdr-acp](hrdr-acp.md)). "Today" names one verified symbol that owns the
operation in this checkout. The seam column names the command, event or snapshot
field that replaces it. A row may span several slices; the last column gives the
one in which the seam row first appears.

| Operation             | Today                                   | Seam command / event / snapshot field                                                                                                  | Slice                                                                                        |
| --------------------- | --------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------- |
| Prompt                | `submit_input`                          | `SessionCommand::Submit`, `CommandAck::Accepted`, `Steered` record                                                                     | slice 1                                                                                      |
| Queue and busy order  | `InputQueue::submit`                    | host `InputQueue`, `SessionSnapshot.queued`, `SubmitOutcome::Queued`                                                                   | slice 1 (messages), slice 4.3 (commands)                                                     |
| Cancel turn           | `cancel_in_flight`                      | `SessionCommand::Cancel`, `CommandAck::Cancelled`, `SessionSnapshot.status`                                                            | slice 1 (main), slice 4.3 (per-agent)                                                        |
| Interrupt and flush   | `interrupt_and_flush`                   | `SessionCommand::Cancel` with relaunch/flush option, host park+turn supervisor                                                         | slice 4.3                                                                                    |
| `!` shell and cancel  | `user_shell_command`                    | `SessionCommand::UserShell` / `CancelUserShell`, `SessionSnapshot.background`                                                          | slice 4.4 (hub slice 5.3)                                                                    |
| Slash commands        | `App::handle_slash_origin`              | typed `SessionCommand` subset, classification type in `hrdr-agent`                                                                     | slice 4.4 (hub slice 5.3)                                                                    |
| Model                 | `CommandHost::set_model_ref`            | `SessionCommand::SwitchModel`, `SessionSpec.model`, `SessionSnapshot.model`                                                            | slice 1 (`SessionSpec.model`), slice 4.4 (switch)                                            |
| Effort and temp       | `TuiHost::set_effort`                   | `SessionCommand::SetEffort` / `SetTemp`, `SessionSnapshot.effort`                                                                      | slice 4.4                                                                                    |
| Mode                  | `mode_cmd_origin`                       | `SessionCommand::SetMode`, `SessionSnapshot.mode`                                                                                      | slice 4.4 ([hrdr-acp](hrdr-acp.md) later)                                                    |
| Ask answer            | `AskQueue::channel`                     | `SessionEventBody::Ask` / `AskClosed`, `SessionCommand::Answer`, `SessionSnapshot.pending_asks`; the host fails closed until slice 4.1 | slice 4.1 (interactive), `hrdr mcp` ([mcp-server.md](../mcp-server.md)) (fail closed)        |
| Guardrail approval    | `request_guardrail_approval`            | `SessionEventBody::Ask` (`AskKind::Guardrail`) + `SessionCommand::Answer`                                                              | slice 4.1 (interactive), `hrdr mcp` ([mcp-server.md](../mcp-server.md)) (fail closed)        |
| Compaction            | `spawn_compaction`                      | `SessionCommand::Compact`, `SessionSnapshot.status`, Notice records, `Live` usage                                                      | slice 4.4                                                                                    |
| Goal                  | `CommandHost::goal`                     | `SessionCommand::Goal`, `SessionSnapshot.goal`                                                                                         | slice 4.4                                                                                    |
| Todos                 | `todo_list` / `AgentEvent::TodoUpdated` | `SessionSnapshot.todos` (live state event, not transcript)                                                                             | slice 4.4                                                                                    |
| Background tasks      | `BackgroundTask`                        | `SessionSnapshot.background`, host deliveries, `Narrowing.no_background`                                                               | slice 4.4 (hub slice 5.1)                                                                    |
| Sub-agent view        | `AgentRegistry` / `PaneSet::sync`       | `Record { agent: AgentRef, .. }`, `SessionSnapshot.subagents`, `SubagentSummary`                                                       | slice 1 (stream), slice 4.3 (`SubagentSummary`, panes), slice 5.1 (hub children)             |
| Sub-agent steer       | `send_to_subagent`                      | `SessionCommand::Submit { to: AgentRef::Sub(..), .. }`                                                                                 | slice 4.3                                                                                    |
| Sub-agent control     | `SubagentTool`                          | `SwitchModel` / `Compact` / `Cancel { to: Sub(..) }`; model tools stay model-driven                                                    | slice 4.4 (hub view-only, slice 5.1)                                                         |
| Save                  | `App::autosave` / `Session::save`       | `Persistence::Save`, host persists on turn end, cancel and close                                                                       | slice 2                                                                                      |
| Resume                | `resume_locked_path`                    | `SessionService::resume` / `attach`, trust re-check                                                                                    | slice 2 (TUI view adopt slice 4.2)                                                           |
| Fork                  | `fork_session`                          | `SessionService::fork`                                                                                                                 | slice 2 (TUI slice 4.2)                                                                      |
| New and clear         | `clear_all`                             | `SessionCommand::New`, `SessionCommand::SetCwd`, `SessionSnapshot`                                                                     | slice 4.4 (hub slice 5.3)                                                                    |
| Rename                | `set_session_label`                     | `SessionCommand::Rename`, `SessionSnapshot.name`                                                                                       | slice 4.4 (hub slice 5.3)                                                                    |
| Export                | `export_conversation`                   | `SessionCommand::Export` (host message read), `strip_for_display`                                                                      | slice 4.4 (hub slice 5.3)                                                                    |
| Usage                 | `render_usage_page`                     | `SessionSnapshot.usage`, `cost_usd`, `cost_partial`, `max_cost_usd`, `quota`, `SessionReport`                                          | `hrdr mcp` ([mcp-server.md](../mcp-server.md)) (status and report), slice 4.4 (live state)   |
| List and picker       | `list_sessions`                         | `SessionService::list`, `SessionSummary`                                                                                               | slice 2 (TUI picker slice 4.2)                                                               |
| Shutdown              | `request_quit`                          | `SessionHandle::close`, `SessionService::shutdown`, `SessionEventBody::Closed`; cancel→save→`SessionEnd`→unlock                        | slice 1 (`Cancel`, `close`), slice 2 (save and unlock)                                       |
| Trust                 | `apps/hrdr/src/trust_gate.rs`           | `SessionServiceConfig.trust` (service config, not `SessionSpec`), resume re-check                                                      | slice 1 (mode), slice 2 (re-check)                                                           |
| Attachments           | `prepare_outgoing_tracked`              | `SessionCommand::Submit` with `Steer` (display text, sent text and attachments)                                                        | slice 1 (`Steer` schema), [messaging-router](messaging-router.md) slice 1 (router `Message`) |
| Restored runs         | `restore_subagent_rows`                 | host restores on resume, `SessionSnapshot.subagents`                                                                                   | slice 2 (TUI slice 4.3)                                                                      |
| Hub history, backfill | none                                    | `SessionHandle::history`, durable store, hub on-demand fetch, PWA lazy load                                                            | slice 2 (host), slice 5.2 (store and fetch), hub-tui-parity Slice 10 (PWA lazy load)         |
| Hub registration      | `build_hub_registration`                | `SessionSnapshot` → registration/status; host drives child register/retire                                                             | slice 5.1                                                                                    |
| Hub offline           | `mark_connection_offline`               | `Disconnected` hub run state; host outlives clients, never invents turn end                                                            | slice 5.1 (wire), hub-tui-parity Slice 14 (signal UI)                                        |
| Hub reconnect         | `HubStreamCursor`                       | hub epoch/seq separate from host `EventCursor`; canonical `seq`/`at_ms`, record outbox                                                 | slice 5.1                                                                                    |

Frontend-specific commands (theme, verbose, panels, pickers) stay in the
frontend. TUI-only commands stay TUI-only.

## Design rules

| #   | Binding rule                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| --- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1   | One stamped `hrdr_transcript::Event`/`Record` ([transcript-core](transcript-core.md) stamped slices first); `EventCursor` is separate from `Event.seq`. No second stamping path.                                                                                                                                                                                                                                                                                                          |
| 2   | Every frame carries `AgentRef`; the host streams every agent. TUI panes, hub children and ACP children are consumers. No TUI event forwarding.                                                                                                                                                                                                                                                                                                                                            |
| 3   | Host reserves and launches the turn atomically; no frontend calls `begin_turn`.                                                                                                                                                                                                                                                                                                                                                                                                           |
| 4   | Slice 1's `Submit` uses one submit function over `InputQueue` inside the host (`registry.submit_and_reserve`). It has **not** moved onto `MessageRouter::send` yet: moving it there is in [messaging-router](messaging-router.md) slice 2, before or after agent-seam 4.4. `Message` carries `Steer` (display text, sent text and attachments); the in-session `Receipt` is to carry admission (slice 1 of the router answers `SendStatus`). No direct `InputQueue` path from a frontend. |
| 5   | `SessionHost` is the sole writer of `Session`/`TranscriptLog`/`SessionLock`/`SessionState`; TUI save writer is deleted. Hub writes only its node partition.                                                                                                                                                                                                                                                                                                                               |
| 6   | Multiple clients attach to one host; `Ask` broadcasts to all interactive clients, first valid answer wins, others get `AskClosed`. No privileged client.                                                                                                                                                                                                                                                                                                                                  |
| 7   | The host lives in the process that started it (TUI, `hrdr mcp`/`hrdr acp` or its detached owner, ephemeral `hrdr run`); the hub never hosts sessions. Node loss is hub `Disconnected`, never an invented turn end.                                                                                                                                                                                                                                                                        |
| 8   | `SessionPolicy` is enforced in `hrdr-agent`'s tool gate (`ToolContext`): ACP sets `no_background`, `no_watches`, `no_messaging`; MCP sets `no_messaging`; callers only narrow.                                                                                                                                                                                                                                                                                                            |
| 9   | Seam carries raw canonical records; display cleaning is a view projection ([transcript-core](transcript-core.md) display slices).                                                                                                                                                                                                                                                                                                                                                         |
| 10  | ACP uses `SessionService`/`SessionHandle`; `acp/server/*` is only a translator.                                                                                                                                                                                                                                                                                                                                                                                                           |
| 11  | Hub commands arrive as `SessionCommand`; delete TUI forwarding, registration derivation and hub command routing (slice 5.1).                                                                                                                                                                                                                                                                                                                                                              |
| 12  | Hub commands are seam commands to the host, then `Submit` reaches the host submit function (through `MessageRouter::send` once that function moves onto the router in messaging-router slice 2; it still calls `submit_and_reserve`); hub is not a router transport.                                                                                                                                                                                                                      |
| 13  | The command classification type (input-queue slice 1) and command execution (slice 4.4) move to `hrdr-agent`; `CommandHost` becomes UI-only; `QueuedCommand` uses `AgentRef`.                                                                                                                                                                                                                                                                                                             |
| 14  | One breaking hub protocol bump after the seam: canonical stamped records + `AgentRef`/child ids + `State`/`SessionEventBody::Ask`/`SessionEventBody::AskClosed`/`Disconnected`. Stale v3/v4 wire text in [hub-tui-parity](hub-tui-parity.md) is replaced.                                                                                                                                                                                                                                 |
| 15  | [transcript-core](transcript-core.md)'s node-partitioned durable format and fetch-on-demand win over a separate hub append log.                                                                                                                                                                                                                                                                                                                                                           |
| 16  | `SessionSpec.model` is validated against hrdr-configured providers; no trust, sandbox, key or cost fields from a caller.                                                                                                                                                                                                                                                                                                                                                                  |
| 17  | `wait` reads host log/durable records with a cursor and bounded page, not the registry's in-memory ring.                                                                                                                                                                                                                                                                                                                                                                                  |
| 18  | Typed `SwitchModel`/`SetEffort`/`SetMode` enter the seam in the slice that first uses them; ACP exposes them only in its later capability slice.                                                                                                                                                                                                                                                                                                                                          |
| 19  | The host installs its one `AskQueue` on every agent it creates; `AskKind` covers `Question`, `Guardrail` and `ProviderPermission`.                                                                                                                                                                                                                                                                                                                                                        |
| 20  | `SessionStart`/`SessionEnd`, MCP connect, agent build and the wait for background work move to the host; local-IPC registration and admission stay in apps (`peer_inbox`, `set_messaging`) until [messaging-router](messaging-router.md) unification.                                                                                                                                                                                                                                     |
| 21  | `hrdr run` is `Ephemeral` and saves nothing; multi-turn persistence belongs to `hrdr mcp` and `hrdr acp`.                                                                                                                                                                                                                                                                                                                                                                                 |

## Prerequisites

From [transcript-core](transcript-core.md), for slice 1: slice 2a-2 (`Record`
move), slice 2b (stamped core `Event`), slice 2c (per-agent `StampSource` and
its producers) and slice 2e (`hrdr run --json` stamps) — all done. No display
slice (A, B or C) is a prerequisite for slice 1. For slice 2:
[transcript-core](transcript-core.md) slice 2d (durable record fields) — done.
For slice 5.2: [transcript-core](transcript-core.md)'s storage seam (Slice 2) —
in progress: the `SessionStore` layout seam landed 2027-01-01, the hub adoption
and the relative sub-agent paths remain.

Slice 1 does not depend on [messaging-router](messaging-router.md): its `Submit`
uses one submit function over `InputQueue` inside the host, and moving that
function onto `MessageRouter::send` is in that plan's slice 2 (it has not
happened). [messaging-router](messaging-router.md) slice 2 delivers the
local-IPC and network inbound paths through the router;
[messaging-router](messaging-router.md) slice 4 deletes `Transport`/`InProcess`.

[input-queue](input-queue.md) slice 1 (classification and the ordered
`QueuedCommand` variants) is needed by slice 4.4, which moves command execution
into `hrdr-agent`.

`hrdr mcp` ([mcp-server.md](../mcp-server.md)) was slice 3 here and depends on
slice 2 here. [hrdr-acp](hrdr-acp.md) (`hrdr acp`) waits for slice 2 here, the
shared MCP protocol module from `hrdr mcp` and
[transcript-core](transcript-core.md)'s display Slice B, and may run beside
slices 4 and 5; its cross-load test also waits for `hrdr mcp`'s saved sessions.

## Slices in build order

1. **Seam V1 and `hrdr run` on it.** — **done** (2026-12-29). New
   `crates/hrdr-agent/src/session_host/*`; `apps/hrdr/src/headless.rs` becomes
   rendering only. The types are exactly the code block above (identity,
   `SessionSpec`, commands, events, snapshot, `WaitOutcome`, `SessionError`).
   The host owns startup, the one `AskQueue` (asks refused inside the host),
   per-agent turn tasks, atomic turn reservation and all-agent `Record`
   streaming. Host notices (MCP connect, `SessionStart`, idle nudge) are
   main-agent `Record::Notice` events stamped from its `StampSource`. It also
   owns the wait for background work and sub-agents, the idle nudge and the
   delivery turns, carried over from `hrdr run`, which lands that behaviour
   before this slice: a run waits for every running row that reports by itself
   (the host sets `AfterTurnEnd::WaitedFor` for an `Ephemeral` session), and
   reports owed get a turn. The client prints its 30 s heartbeat from `Waiting`,
   closes local-IPC admission at the first `TurnEnded`, and calls `close` and
   exits at a `Failed` turn or at `Idle`, acting on `Idle` only from a snapshot
   taken after admission is closed; its exit class comes from the `TurnOutcome`s
   (`Hook` is `other`, and any `MaxSteps` turn makes the run `max_steps`).
   `Submit` calls the one submit function over `InputQueue` inside the host
   (`registry.submit_and_reserve`); it has not moved onto `MessageRouter::send`,
   which is in [messaging-router](messaging-router.md) slice 2. **Done:**
   `hrdr run` drives a turn through `start`/`Submit`/`wait` with no session file
   and the same exit classes; two concurrent `Submit`s yield one `Started`; an
   ask is refused inside the host; `Cancel` settles open tools and returns
   restored items; `SessionEnd` runs once per run, also after a failed turn;
   existing `hrdr run` tests stay green. **Depends:**
   [transcript-core](transcript-core.md) slices 2a-2, 2b, 2c and 2e, and
   `hrdr run`'s wait for background work. Not
   [messaging-router](messaging-router.md) slice 1, not
   [transcript-core](transcript-core.md)'s storage seam or durable record
   fields, not any display slice.

2. **Save, lock, list, resume, fork, close.** — **done** (2026-12-29).
   `session_host/persist.rs`, `resume.rs`, `list.rs`, `fork.rs`; `SessionHost`
   becomes the sole writer.
   `SessionService::{attach,list,resume,fork,shutdown}`,
   `SessionHandle::history` and `SessionEventBody::Closed`; trust re-check on
   resume; `close` gains save and unlock. `SessionSpec` gains `name` and
   `profile` (the agent profile's name, `Option<String>`, persisted in
   `SessionState`);
   `SessionSummary { id, cwd, name, live, status, updated_at_ms, model }` is
   what `list` returns. **Done:** turn/cancel/close persist and release the
   lock; a second host resumes the conversation and refuses while the lock is
   held; stale locks are reaped; torn lines tolerated. **Depends:** slice 1 and
   [transcript-core](transcript-core.md) slice 2d (durable record fields). Not
   [transcript-core](transcript-core.md)'s storage seam.

3. **`hrdr mcp`** (slice 3 here; shipped 2026-12-29 —
   [mcp-server.md](../mcp-server.md)). Nine session tools, stdio protocol,
   detached owner IPC, safety rules and first-use proof. **Depends:** slice 2.

4. **TUI on the seam.**
   - 4.1: attach a host for main prompt, events, cancel and interactive `ask`
     (`SessionEventBody::Ask`, `SessionEventBody::AskClosed`,
     `SessionCommand::Answer`, `SessionHandle::launch_main`,
     `SessionSnapshot.pending_asks`; adds `AskPolicy::Interactive`). Files:
     `crates/hrdr-tui/src/app.rs`, `crates/hrdr-tui/src/app/turn.rs`,
     `crates/hrdr-tui/src/app/interrupt.rs`; host `AskQueue` wiring. **Done**
     (2026-12-30): the main prompt, host turn launches, main events and cancel
     go through `SessionHandle` instead of `App::agent`/`TurnMsg`; an
     interactive ask is answered in the TUI; `/new`, `/resume`, `/fork` and
     jail-resume detach and re-attach the host so stale events and asks cannot
     bleed across sessions; startup, resume, save and per-agent panes stay in
     the TUI until 4.2 and 4.3. **Depends:** slice 1.
   - 4.2: host owns startup, auto-resume, hooks, MCP connect, save and restore;
     the TUI view adopts `SessionSnapshot` (`SessionEventBody::State`).
     Requirement (owner, 2026-12-21): the host builds no session agent or
     main-pane state until the auto-resume decision says there is nothing to
     resume, and builds a resumed session's agent from that session. Files:
     `crates/hrdr-tui/src/app/startup.rs`, `crates/hrdr-tui/src/app/session.rs`,
     `crates/hrdr-tui/src/app/jail_resume.rs`; host startup module. **Done:**
     the TUI save/resume writer is gone (the host is the sole writer); the
     startup and auto-resume decisions run in the host; a resume never builds
     the launch-config agent or main pane first; the TUI renders adopted state.
     **Depends:** slice 2 and slice 4.1.
   - 4.3: per-agent turns and panes from host streams, `AgentRef` steering,
     `Cancel` with the interrupt-and-flush supervisor. On a session switch,
     running sub-agents of the session left keep their own session, cost, report
     and pane; re-check background commands and a model switch superseded by a
     resume, which today can reach the adopted session too. Files:
     `crates/hrdr-tui/src/app/panes.rs`, `crates/hrdr-tui/src/app/send.rs`,
     `crates/hrdr-tui/src/app/interrupt.rs`, `crates/hrdr-tui/src/app.rs`; host
     per-agent turn map. **Done:** sub-agent panes render from the host stream;
     focused steer, cancel and interrupt-and-flush go through `SessionCommand`
     per `AgentRef`; `SubagentSummary` first appears in
     `SessionSnapshot.subagents` here (`SubagentId`, parent, label and status);
     `turn_handle` is gone; after a session switch, a sub-agent still running
     from the session left adds nothing to the adopted session's cost, report or
     panes; a background command or model switch superseded by a resume does not
     reach the adopted session. **Depends:** slice 4.2.
   - 4.4: session and agent commands through typed `SessionCommand`
     (`UserShell`, `CancelUserShell`, `Compact`, `SwitchModel`, `SetEffort`,
     `SetTemp`, `SetMode`, `Goal`, `New`, `Rename`, `SetCwd`, `Export` and the
     slash-command subset) and `SessionSnapshot` live fields (`mode`, `effort`,
     `goal`, `name`, `todos`, `background`, `usage`, `quota`). Files: host
     `crates/hrdr-agent/src/session_host/commands.rs`,
     `crates/hrdr-tui/src/app/commands/*`. Execution of session commands moves
     here from `hrdr-app` and the TUI into `hrdr-agent`. **Done:** typed
     `SessionCommand` variants reach `hrdr-agent`'s command executor from the
     host; every model or transcript slash command reaches the seam as
     `SessionCommand`; `CommandHost` is UI-only. **Depends:** slice 4.3,
     [input-queue](input-queue.md) slice 1 and
     [transcript-core](transcript-core.md) Display Slice C (`/export`).

5. **Hub on the seam**, as three slices. Here are the protocol and the host
   side; [hub-tui-parity](hub-tui-parity.md) owns what the PWA shows and does,
   and [transcript-core](transcript-core.md) Slice 6 its WASM rendering.
   - 5.1: one breaking protocol bump after v6 carrying canonical stamped
     records, `AgentRef`/child ids, `State`, `SessionEventBody::Ask`/
     `SessionEventBody::AskClosed` and `Disconnected`, with large tool payloads
     as continuation records; the node client is a `SessionClient`; child
     register/retire derive from host `SessionSnapshot.subagents` with no
     parallel hub child-metadata copy duplicating the session store. Files:
     `crates/hrdr-agent/src/hub/protocol.rs`,
     `crates/hrdr-agent/src/hub/client.rs`,
     `crates/hrdr-agent/src/hub/server/*`, `crates/hrdr-tui/src/app/hub.rs`
     deletions, `docs/hub.md`. **Done:** `forward_agent_event_to_hub`, TUI hub
     command routing and registration derivation are gone; the dead
     `HubEvent::UserMessage` is removed; notices keep their produced order and
     `HubServerState::record_event` injects none; `bound_hub_event` no longer
     truncates per field; the hub serves every agent and event kind.
     **Depends:** slice 4.4.
   - 5.2: hub durable store (`--state-dir`) and history through
     [transcript-core](transcript-core.md)'s storage seam, with fetch-on-demand.
     This slice implements it; [transcript-core](transcript-core.md) Slice 5
     owns the node-partitioned format and [hub-tui-parity](hub-tui-parity.md)
     Slice 7 keeps only what is its own (hub-only state, retention numbers,
     permissions). Scope: `--state-dir`/`HRDR_HUB_STATE_DIR` with a validated
     path and an XDG data dir default, wired through `HubServerConfig` and the
     CLI; node sessions fetched on demand; existing TUI-written session files
     read where configured; persisted sessions loaded at startup, lazily or
     paged; concurrent ingest and history reads; a failing disk reports storage
     errors without stopping live streaming. Files:
     `crates/hrdr-agent/src/hub/server/{state,store,http}.rs`. **Done:** hub and
     TUI sessions share one layout; the hub fetches node sessions on demand;
     after a restart, list and history are there before a node reconnects and
     SSE resumes with no duplicates; a closed and reopened PWA reads history; an
     invalid or read-only state dir is refused; a disk failure leaves live
     streaming up. **Depends:** slice 5.1 and
     [transcript-core](transcript-core.md) Slice 2 (storage seam).
   - 5.3: remote commands: non-interactive command forms, captured `!` output,
     server-side authorization and confirmation, the session-list push stream
     and the offline transition on open streams. Files: hub HTTP routes, node
     client commands, `docs/security.md`. **Done:** a remote slash/`!` command
     runs with captured output under an enforced classification and confirmation
     policy; the session list pushes changes and lost nodes are reported
     disconnected. **Depends:** slice 4.4 and slice 5.1.

6. **[hrdr-acp](hrdr-acp.md): `hrdr acp`.** ACP v1 wire and translator over this
   seam. Waits for slice 2 here, the shared MCP protocol module from `hrdr mcp`
   and transcript-core's display Slice B, and may run beside slices 4 and 5 (its
   cross-load test also waits for `hrdr mcp`'s saved sessions); its tool-policy
   gate in `hrdr-agent` should land before or with slice 4.4.

## Decided by the owner (2026-12-26)

- A run keeps going after its MCP client closes, until it is told to stop
  (detached owner; see [mcp-server.md](../mcp-server.md)).
- A second session that can write in the same working directory is refused; a
  read-only one may run beside it.
- An optional cost cap over all sessions, beside the one per session
  (`mcp_max_cost_total`).
- `cron` is removed; the repeating watch stays.
- Switching sessions: running sub-agents stay with their own session — cost,
  report and pane included. Built in slice 4.3.
