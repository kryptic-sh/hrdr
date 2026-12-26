# Full hub ↔ TUI parity

Status: **in progress** — Slice 1 (Svelte 5/Vite PWA migration, embedded build,
service worker, Vitest and Playwright E2E, CI freshness gate) and Slice 2
(sanitized GFM Markdown, per-entry cache, quiet streaming parses, windowed
transcripts, bounded retention and benchmark) shipped 2026-12-20 and are
recorded in [hub.md](../hub.md). Slice 6a-1 (minimal view-only child wire)
shipped 2026-12-20; 6a-2 TUI forwarding is deleted by
[agent-seam](agent-seam.md) slice 5.1. Remaining slices are below; the owner
decisions are at the end of the plan.

**Hub on the session seam (owner, 2026-12-26).** [agent-seam](agent-seam.md)
replaces TUI forwarding with one `SessionService`/`SessionHandle` seam:
canonical stamped records with `AgentRef`, coalesced `State`, `Ask`/`AskClosed`
and `Disconnected`, carried in one breaking hub protocol bump (after v5). The
hub is a network stack and a `SessionClient`; it never hosts agent sessions.
Slices 3–5 (projection echoes, live state, stamps), 6a-2 TUI forwarding, most of
Slice 9 TUI backfill and Slice 12 TUI command forwarding are replaced by the
seam, host commands and the node client. Slice 16 is resolved: `hrdr run` is
ephemeral and unregistered; hub visibility comes from host processes running a
hub node client. Keep 6a-3, 10, 11, 13 (auth), 14, 15, 17.

The shipped hub work (recorded in [hub.md](../hub.md)) made `hrdr hub`
deployable: collision-free `hub_session_id` identities, fail-closed node
allowlists, hardened HTTP auth, a streaming PWA, protocol v5 (with minimal child
wire), replay/gap handling and graceful shutdown. This plan closes the remaining
gap between what the TUI shows/does and what the hub/PWA can show/do: durable
transcript storage, backfill, complete entry rendering, Markdown, sub-agent
transcripts, remote command execution and the live defects recorded in the
backlog
([hub restart or `Reset` duplicates events](../backlog/hub-restart-reset-duplicate-events.md),
[hub transcript not backfilled](../backlog/hub-durable-history.md)).

The tree at this plan's writing (protocol v5, `HUB_PROTOCOL_VERSION = 5`,
prologue `hrdr-hub-v5`, command domain `hrdr-hub-command-v5`):

- `HubEvent` has `TextDelta`, `ReasoningDelta`, `ToolStart`, `ToolOutput`,
  `ToolEnd`, `Notice`, `StatusUpdate`, `AskPrompt`, `TurnStart`, `TurnEnd`,
  `Usage`. `HubCommand` has `Prompt`, `Steer`, `Cancel`, `AskReply`. Serde uses
  `deny_unknown_fields`, so adding variants or fields is a wire break and needs
  the next protocol version bump (v6).
- `HubServer` keeps a per-session memory-only replay ring (default 500 events /
  8 MiB, `DEFAULT_HUB_REPLAY_CAPACITY`, `DEFAULT_HUB_REPLAY_MAX_BYTES`), evicts
  offline records past `HUB_MAX_OFFLINE_SESSIONS`, mints a new `stream_epoch`
  when a record is created, and has no durable store or history endpoint. The
  client outbox is bounded at 256 events / 4 MiB (`HUB_REPLAY_CAPACITY`,
  `HUB_REPLAY_MAX_BYTES`).
- The TUI’s `App::forward_agent_event_to_hub` maps only `Text`, `Reasoning`,
  `ToolStart`, `ToolOutput`, `ToolEnd`, `Notice` and a reduced `Usage`; it drops
  `History`, `Steered`, `PeerDelivered`, `PeerRelayed`, `TodoUpdated` and
  `TurnDone`, and `Usage` drops `decode_ms`, `cached_prompt_tokens`,
  `cache_creation_tokens`, `reasoning_tokens`, `cost_partial` and `rate_limits`.
  Sub-agent events never reach the hub because only the main `App::apply_event`
  forwards.
- TUI `EntryKind` is `Header`, `User`, `Assistant`,
  `Reasoning { text, took_ms }`, `Tool { id, name, args, result, ok, done }`,
  `System`, `Notice`, `Stats`, `Diff`. The durable TUI transcript is the
  append-only JSONL written by `transcript_log::TranscriptLog` under
  `data_dir("hrdr")/sessions/<cwd-slug>/<session-id>.jsonl`; the displayed
  transcript is pruned to the `scrollback` setting (default 500). The durable
  JSONL only records the agent-event fold (`transcript_log::Record`:
  `AgentEvent` values plus `Start`/`Error`/`End` framing; `Record::as_event`
  folds them through `apply_event`). Frontend display chrome pushed through
  `App::push_entry` — `Header`, `Stats`, `Diff`, welcome/refusal/cancel/error
  notices and similar — is not persisted:
  `autosave_writes_the_state_and_it_loads_back_identically` pins that
  `Header`/`Stats`/`Notice` chrome does not round-trip from the JSONL.
- The hub PWA is a Svelte 5 app built with Vite and npm under
  `crates/hrdr-agent/web/hub/` (Slice 1, 2026-12-20); the checked-in built
  static shell (`dist/index.html`, hashed `dist/assets/*`, `dist/sw.js`,
  manifest and icons) is embedded at compile time by
  `crates/hrdr-agent/src/hub/server/pwa.rs` through `build.rs`/
  `include_str!`/`include_bytes!`. Messages render through `marked` 18.4.2 +
  `DOMPurify` 3.5.1 (Slice 2, 2026-12-20) with per-entry caching, debounced
  streaming parses, windowed mounting and bounded retention; it polls
  `/api/sessions`, renders `tool_start`/`tool_output`/`tool_end` as tool cards
  and reasoning at full height, and is covered by Vitest unit/component tests,
  Playwright headless Chromium E2E, and Rust HTTP route/header/CSP tests.
- TUI `EntryId` is process-local and not serialized; `transcript_log::Record`
  also carries no entry ids. Stable ids for backfill/dedupe therefore have to be
  added, not assumed.

Every slice confirms its findings on the tree before coding and lands with
tests; the coder–reviewer loop and full verification gate apply to each slice.

## Slice order

### Slice 3 — Superseded by the seam's hub protocol bump

**Replaced:** protocol v4's canonical-entry events, per-field chunking and
`HubEvent` projection are gone. One breaking bump after v5 carries canonical
stamped `hrdr_transcript::Record` frames with `AgentRef`/child ids, coalesced
`State`, `Ask`/`AskClosed` and `Disconnected`, with large tool payloads split
into continuation records; hub `EventCursor` stays separate from `Event.seq`.
Built in [agent-seam](agent-seam.md) slice 5.1; no separate slice here.

### Slice 4 — Superseded by the seam's all-agent canonical stream

**Replaced:** there is no TUI transcript mirror, no `forward_agent_event_to_hub`
and no entry durability classification. `SessionHost` streams every agent's
canonical stamped `Record` frames with `AgentRef`; the node client maps them
onto the hub protocol, and the hub store writes the node's shared session tree
([transcript-core](transcript-core.md) Slice 5). Stable ids come from
`EntryKey { agent, seq }`. Built in [agent-seam](agent-seam.md) slice 5.1.

### Slice 5 — Superseded by the seam's `State` snapshots

**Replaced:** `SessionHost` emits coalesced `SessionSnapshot` (`State`) frames
on change; the node client derives registration and capabilities from them.
Hub-side authorization and capability enforcement stay hub-side
([agent-seam](agent-seam.md) slice 5.1, with the list push stream in slice 5.4).

### Slice 6 — Sub-agent transcripts and identity

**Status: partially implemented / not done (2026-12-20).** Owner decision 4
resolved 2026-12-20: minimal live **view-only** child sessions now, with no
prompt/cancel and with restored/finished durable child history deferred to
Slices 7/8/9. The implementation is split:

- **6a-1 (landed 2026-12-20):** protocol v4 minimal child wire
  (`HubChildRegistration`, `ChildRegister`/`ChildRetire`, `UserMessage`,
  `HubEventUpload.child_id`), hub server child records (derived `hc_<hex>` ids,
  inherited metadata, view-only capabilities, own epoch/replay/stream, child
  caps, parent cursor sharing, view-only 403 command routes, offline/takeover/
  switch/eviction propagation, optional summary fields), and hub client
  `register_child`/`retire_child`/`send_child_event` with reconnect ordering,
  session-switch clearing and shared outbox bounds. Tested in
  `crates/hrdr-agent/src/hub/{protocol,server,client}.rs`; README/changelog
  updated. The v4 bump landed under 6a-1 ahead of Slice 3's full entry wire; the
  tree is now at v5.
- **6a-2 (deleted, 2026-12-26):** TUI forwarding is replaced by the host's
  all-agent `Record` stream with `AgentRef` and durable `SubagentId`
  ([agent-seam](agent-seam.md) slice 5.1). Child register/retire is driven by
  host `SessionSnapshot.subagents`, not `task#N` registry keys.
- **6a-3 (pending):** PWA sub-agent transcript/child selector UI.

Restored/finished durable child history still requires Slices 7/8/9. The seam's
host streams every agent's records, so child events no longer need registry
forwarding.

- Model sub-agents as child transcripts under their owning hub session with the
  durable `SubagentId`, parent pointer and display label. Include sub-agent
  entries and live state in the protocol and durable store.
- Derive child register/retire and events from the host's
  `SessionSnapshot.subagents` and `Record` frames; include restored/finished
  retained runs and their durable transcripts, preserving parent/child ownership
  and retention.
- Expose sub-agent sessions/transcripts in `/api/sessions` (or a child list on
  the parent), history and SSE; PWA displays sub-agent transcripts and state
  (pane/sub-agent selector) without mixing them into the main transcript.
- Tests: delegated sub-agent events reach the hub and PWA child view; restored
  finished sub-agent history backfills; released/evicted runs follow retention;
  sibling/main transcripts do not leak into each other; authorization and
  capability checks for child routes.

**Done when** every sub-agent transcript is readable through the hub with stable
identity, parent linkage and retention, and appears in the PWA alongside the
main transcript.

**Open decision:** restored/finished child history and backfill remain in Slices
7/8/9 (remote sub-agent prompt/cancel control stays deferred, view-only since
2026-12-20).

### Slice 7 — Durable hub store (`hrdr hub --state-dir`)

The hub must retain transcripts when the PWA was closed and across hub restarts.

**Scope (owner, 2026-12-26):** the node-partitioned format is owned by
[transcript-core](transcript-core.md) Slice 5, and the store itself is built in
[agent-seam](agent-seam.md) slice 5.2. This slice keeps only what is its own:
hub-only state, retention and permissions. One Done, there (5.2's).

- Add explicit hub state storage configured by `--state-dir` (and the
  environment/config key chosen per naming rules, e.g. `HRDR_HUB_STATE_DIR`),
  with validated paths, owner-only permissions where the platform supports them
  (state the Windows coverage gap if ACLs are not implemented), and a documented
  default location. Wire it through `HubServerConfig` and the CLI.
- Keep hub-only state under `<state-dir>/hub/` (anything the hub needs that is
  not a session file), never inside the node-partitioned session tree.
- Load persisted sessions on startup (lists and history available before/without
  a node reconnecting), retain bounded offline sessions beyond the current
  in-memory eviction, and enforce retention bounds (entries/bytes/age/sessions)
  with visible cleanup and metrics. Never persist secrets or raw credentials;
  keep logs/access logs free of prompt/tool content where they are today.
- Bound memory and disk: store/load lazily or page, cap per-session/per-hub
  storage, handle concurrent ingest/history reads, and do not let a failing disk
  take down live streaming (report/surface storage errors).
- Tests: hub restart preserves list/history and resumes SSE without duplicate
  replay; closed-PWA then reopen reads history; retention eviction and bounds;
  concurrent writers/readers; invalid/read-only state dir; CLI parse/validation
  and permissions. Torn/corrupt line recovery is tested with the shared seam
  ([transcript-core](transcript-core.md) Slice 2's round-trip suite).

**Done when** `hrdr hub` has a documented state dir with owner-only permissions,
hub-only state, retention bounds and CLI validation are tested, and no hub-only
durable schema duplicates the session tree. **Decided (owner, 2026-12-21):** the
store is the TUI's own session tree and files per node,
`<state-dir>/nodes/<node-fingerprint>/sessions/…`, with hub-only state under
`<state-dir>/hub/`, written through the shared storage seam
([transcript-core](transcript-core.md) Slice 5). The default root is decided
(owner, 2026-12-26): XDG data dir with JSONL files.

### Slice 8 — History/state HTTP API and durable SSE catch-up

- Add authenticated, bounded HTTP APIs over the durable store and live registry:
  session list metadata (including persisted/offline/child sessions),
  per-session state snapshot (run state, ask prompt, todo list, usage/limits as
  available), and paginated/cursor-paginated transcript history with stable
  entry ids, ordering and dedupe. Define request/response validation, caps,
  error codes and auth checks consistent with existing routes.
- Make SSE catch-up durable and idempotent: cursors/last-event IDs address the
  durable log, a hub restart no longer replays already-delivered entries as new
  ones, gap/reset controls are explicit, and clients can resume from history.
  Document/implement offline and unknown-session semantics for non-PWA clients
  (unknown session 404; offline command 409; open streams receive an explicit
  online/offline transition or documented close/retry signal) instead of relying
  only on the PWA’s local handling.
- Add session-list/state push (a hub-wide SSE stream or equivalent) so
  additions/metadata/online-offline changes no longer depend on the 4-second
  poll; keep polling as a fallback/degraded path.
- Tests: pagination/cursor boundaries, auth failures, unknown/offline sessions,
  restart catch-up with no duplicates, concurrent subscribe-during-write,
  session-list push transitions, response caps and truncation markers.

**Done when** history/state/list APIs are durable and documented, SSE resumes
without duplicates across restarts, offline/non-PWA semantics are explicit and
tested, and the PWA can read history and receive list updates without polling as
its primary mechanism.

**Decided (owner, 2026-12-26):** one hub-wide SSE stream for the session list
and an explicit online/offline frame for open streams (decision 7).

### Slice 9 — Host history and hub fetch on demand

**Re-scoped (owner, 2026-12-26):** [transcript-core](transcript-core.md) Slice
5's node-partitioned shared session tree replaces the TUI backfill path.
`SessionHandle::history` reads durable records and the hub fetches node sessions
on demand ([agent-seam](agent-seam.md) slice 5.2), rather than the TUI pushing a
transcript mirror.

- On connect and reconnect, the node client reconciles the host's event cursor
  with the hub's stored history using `EntryKey { agent, seq }`: fetch missing
  prior records in bounded chunks, map live `SessionEvent` frames onto the hub
  cursor/epoch, and merge without duplicates or reordering.
- Carry the session's cost into the hub's history from the JSONL's `cost`
  records (`transcript_log::Record::Cost`, `TranscriptCost`), so a history read
  after a hub restart shows the session total (`≥ $X` when it is a floor). Test:
  a hub restarted after a priced session shows that session's cost from history.
- Apply the rename policy (decision 3, owner 2026-12-26: history moves with a
  renamed session) for `/new`, resume, fork and rename, with the hub store and
  host history agreeing on which side is authoritative.
- Do not send the whole transcript as one frame; respect caps with chunked
  backfill and bounded outbox/retry. Backfill must be idempotent under repeated
  reconnects and hub restarts.
- Tests: host with existing durable transcript connects to an empty hub and the
  PWA sees every agent's canonical records; reconnect after dropped events
  converges with no duplicates/reordering; hub restart then reconnect resumes
  cleanly; live events during backfill merge correctly; identity alias/merge per
  the chosen policy; large transcript chunking and cap tests.

**Done when** a newly connected or reconnected host restores its durable records
via idempotent, ordered fetch/on-demand backfill and converges with live events
under the chosen identity policy without orphans or duplicates.

**Decided (owner, 2026-12-26):** history moves with a renamed session (decision
3); this slice's identity tests are written against it.

### Slice 10 — PWA history, dedupe, and offline cold read

- Load session list and transcript history from the durable API, paginate older
  history on demand, and merge with live SSE by stable entry identity/revision
  (updates replace/append in order, never duplicate).
- Bound the initially loaded/rendered transcript by a **size budget, not a turn
  count**: render only the newest entries that fit the transcript payload/render
  byte budget (define the exact metric and default in this slice; always include
  the newest entry even when it alone exceeds the budget), then lazy-load older
  entries from durable history when the user scrolls above the loaded
  transcript, preserving the scroll anchor. Cover budget boundaries, oversized
  newest entries, upward-scroll lazy loading and anchor preservation in tests.
- Persist the selected session, cursor, session list and a bounded transcript
  cache locally so a cold PWA opened offline shows what was last seen (not
  blank) and reconnects/resumes cleanly. Define cache invalidation on
  logout/token change/identity change, quota handling and eviction.
- Fix restart/`Reset` duplicate replay: resets clear or reconcile against
  durable history by entry id rather than blindly rendering a full replay over
  existing entries. Preserve offline selection/cursor and show disconnect/
  reconnecting/offline states.
- Explicit UX for offline/unknown-session/offline-command failures (no silent
  prompt loss; commands disabled or refused with clear messages for non-PWA
  clients documented in Slice 8).
- Tests: Node/fake-DOM tests for history merge, duplicate suppression on reset/
  reconnect, cold offline open from cache, cache eviction/logout,
  unknown/offline 404/409 behaviour; service worker still serves only the static
  shell and does not cache authenticated API responses.

**Done when** the PWA reads durable history, loads and renders only the newest
transcript entries within its size budget with lazy upward loading of older
history, survives offline cold open and reconnect/restart without duplicate
entries, and its offline/error behaviour is tested.

**Decided (owner, 2026-12-26):** IndexedDB with a size cap, cleared when the
identity changes (decision 6).

### Slice 11 — PWA complete entry rendering, reasoning stats and list push

- Render every canonical `EntryKind` with the Slice 2 Markdown renderer: user,
  assistant, reasoning (text and metadata), tool cards (args, streaming output,
  result, ok/error, expand/collapse or full-height rules), system/peer notices,
  notice, stats, diff (diff coloring), header/session metadata, ask cards. Match
  the TUI’s information for each entry, including tool failures and command
  output.
- **Reasoning stats without text:** show provider-reported `reasoning_tokens`
  when present; for duration, either measure the actual reasoning block
  (`took_ms`/first-to-last reasoning delta) when reasoning deltas exist, or
  present `decode_ms` explicitly as **whole-round generation time** (not
  reasoning duration), or omit duration when the provider reports neither. Never
  silently invent or estimate a value. Decision 4 (owner, 2026-12-26): provider
  reasoning tokens plus measured duration; show the result alongside reasoning
  text when present and for models that report reasoning without text (for
  example Claude).
- Consume the session-list push stream from Slice 8 (polling remains a fallback)
  so session additions, metadata changes and online/offline transitions update
  promptly.
- Tests: per-entry rendering tests for every kind; no-text reasoning stats with
  provider usage and missing-usage cases; list push updates without waiting for
  the poll interval; snapshot/marker tests updated for the Svelte build.

**Done when** the PWA renders every TUI entry kind, reasoning shows
provider-supported stats when text is absent, and session-list updates are
pushed.

**Decided (owner, 2026-12-26):** provider reasoning tokens plus measured
duration (decision 4); this slice's no-text cases are written against it.

### Slice 12 — Hub commands as `SessionCommand`

**Re-scoped (owner, 2026-12-26):** hub prompts and commands are
`SessionCommand`s sent to the host through the node client; the TUI's
`route_hub_prompt`, `handle_hub_command` and local slash/`!` forwarding go
([agent-seam](agent-seam.md) slices 4.4, 5.1 and 5.4). Host classification and
execution come from [input-queue](input-queue.md) slice 1. Non-interactive
command forms, captured `!` output/result and server-side authorization and
confirmation are [agent-seam](agent-seam.md) slice 5.4 with Slice 13's
classification policy.

### Slice 13 — Command classification, authorization policy and confirmation

- Classify every command exposed remotely: safe/read-only informational,
  mutating but non-destructive, destructive/session-changing, shell-equivalent
  (`!`/`:!`), and local-only/refused. Publish the classification in one place
  and derive API/PWA handling from it.
- Define and enforce the remote authorization model on the hub (not just the
  TUI): who may connect/read history/send prompts/cancel/run shell commands/
  change models or sessions. At minimum, keep the existing documented
  shell-equivalence of bearer/Tailscale admin control; decide whether read-only
  scopes, per-session permissions, or confirmation are needed (see Open
  decisions). Enforce capabilities and auth server-side before dispatch.
- Add confirmation semantics for destructive/session-changing/shell commands
  (for example explicit confirmation request/ack or a configured policy), with
  clear refusal when confirmation is unavailable; audit-log command kind/result
  without secrets or full prompt/tool content.
- Tests: a policy matrix covering every classified command and capability,
  auth/scoping denials, confirmation accept/deny/timeout, no false ack, audit
  log redaction, and PWA UX for disabled/confirm-required actions.

**Done when** every remote command has an explicit classification and enforced
authorization/confirmation policy, with tests and documented semantics.

**Decided (owner, 2026-12-26):** admin only, with confirmation and an audit log
(decision 2).

### Slice 14 — PWA composer and action parity

- Bring the PWA composer/actions to behaviour parity with the TUI’s remote
  surface: multiline input, send/queue behaviour when a turn runs (the hub has
  one prompt route: a prompt to an idle session starts a turn, one to a running
  session is queued for its next round boundary; there is no steer option),
  cancel/stop feedback, ask reply controls and pending-ask state, slash-command
  discoverability/completion or help, `!command` execution feedback, and clear
  offline/unauthorized errors.
- Reflect live state accurately: queued prompts, running/idle/waiting-ask/
  offline status, compacting, model/provider/cwd/name changes, and session-list
  push updates. Keep local UI state consistent when a command is rejected or
  requires confirmation.
- Accessibility/mobile usability where the existing PWA already aims for it
  (touch targets, keyboard submission, focus/scroll preservation, safe-area
  layout).
- Tests: Node/fake-DOM tests for send/queue/cancel/ask/rejection/confirmation,
  live state transitions from pushed events, multiline/keyboard handling,
  offline/unauthorized states, and composer not duplicating/retrying a command.
  Real-browser Playwright E2E coverage uses the headless Chromium gate chosen in
  the resolved browser E2E dependency (`tests/e2e/` and the PWA steps of the
  `linux` CI job).

**Done when** the PWA composer/actions match the remote TUI surface, reflect
live state without polling lag, and have covering tests.

**Resolved:** browser E2E dependency (resolved 2026-12-20; see `docs/hub.md`) —
real-browser Playwright headless-Chromium coverage is required for this slice
via the existing PWA steps of the `linux` CI job.

### Slice 15 — Attachments/images decision and implementation

Decide whether the hub/PWA supports attachments and images end-to-end (see Open
decisions). [images](images.md) (`docs/plan/images.md`) defines TUI attachment
input; the remote side is not designed yet. **Owner requirement (2026-12-20):
when hrdr's file-attachment support lands ([images](images.md) or a broader
implementation), the hub/PWA must also support image and document attachments
end-to-end — not remain text-only.**

- If supported: design an authenticated upload/add flow from the PWA, bounded by
  media type and size, stored through the existing content-addressed attachment
  store (never raw bytes in transcript JSON/SSE), metadata on the entry and
  delivery to the model with the same modality/size checks as the TUI. Render
  thumbnails/links/attachment labels in the PWA, and expose them read-only in
  history. Cover upload auth, size/type limits, storage cleanup, resume/restore,
  and transcript rendering. Do not allow the PWA to read arbitrary hub-machine
  filesystem paths.
- If deferred: explicitly scope the hub/PWA as text-only for now, show a clear
  refusal/notice when a prompt would need an attachment, document the limitation
  in `docs/remote-control.md`/`docs/hub.md`, and keep local file paths private.
  Record the decision in the backlog rather than half-implementing uploads.
- Tests follow the chosen path (upload/auth/limits/render/restore tests, or
  refusal/UX/docs tests).

**Done when** the attachment decision is recorded and either the bounded
end-to-end path or the explicit text-only scope is implemented and tested.

**Decided (owner, 2026-12-26):** no reading of arbitrary files on the hub's
machine (decision 5).

### Slice 16 — Resolved: `hrdr run` is ephemeral and unregistered

**Resolved:** `hrdr run` stays ephemeral (`Persistence::Ephemeral`), saves
nothing and registers no hub client ([agent-seam](agent-seam.md), design rules 7
and 21). Hub visibility comes from host processes running a hub node client; the
hub never hosts agent sessions. No implementation slice here.

### Slice 17 — Remaining polish, docs, coverage and closeout

- Resolve remaining UX/API gaps found during slices (for example protocol
  documentation and versioning notes in `docs/hub.md`/`docs/remote-control.md`,
  hub deployment docs for `--state-dir`/TUI/remote commands, error/usage
  messages, metrics, bounded memory/disk cleanup, and any skip/deferred
  findings).
- Extend the approved Playwright headless-browser E2E gate (wired in Slice 1) to
  cover real DOM/service-worker/offline flows against a running hub; keep the
  Node/fake-DOM + Rust integration coverage and state any remaining gap honestly
  in the backlog.
- Verify the full gate on every slice, perform the final review, update the plan
  index (close this plan when done, delete shipped phase detail from
  `docs/plan/` per convention, keep only binding constraints/decisions in the
  backlog), keep `CHANGELOG.md` updated as slices land, and clean up temporary
  files/build output.
- Closeout tests: the complete TUI→hub→PWA flow with a real hub (history,
  backfill, live tool/entry rendering, Markdown, reasoning, remote slash/`!`,
  offline/reconnect, restart/no-duplicate) is exercised by the chosen test
  stack; any remaining gap is a named backlog entry, not an unstated gap.

**Done when** the plan’s parity goals are verified, open decisions are resolved
or recorded, docs/changelog/backlog/plan index are accurate, and
[hub-tui-parity](hub-tui-parity.md) can be closed.

**Decided (owner, 2026-12-26):** the seven decisions at the end of this plan are
settled; none waits on the owner any more.

## Decided (owner, 2026-12-26)

Each decision names the slice that carries it.

1. **Durable store root (Slice 7):** XDG data dir with `--state-dir`/
   `HRDR_HUB_STATE_DIR` override and JSONL files. Bounds are chosen per decision
   in the closed item.
2. **Remote auth and confirmation (Slice 13):** admin only, with confirmation
   and an audit log.
3. **History across identity changes (Slice 9):** history moves with a renamed
   session.
4. **Reasoning stats (Slice 11):** provider reasoning tokens plus measured
   duration.
5. **Attachments and images (Slice 15):** no reading of arbitrary files on the
   hub's machine.
6. **PWA offline cache (Slice 10):** IndexedDB with a size cap, cleared when the
   identity changes.
7. **Session-list stream and offline signalling (Slice 8):** one hub-wide SSE
   stream with an explicit online/offline frame.

Sub-agent control (Slice 6) was resolved 2026-12-20 as view-only; the headless
`hrdr run` hub client (Slice 16) is resolved as ephemeral and unregistered.

## Considered and deferred

- **Moving `hrdr hub` into its own project** was floated and deferred (“we can
  do it later”). It is not a slice here; the hub stays in
  `crates/hrdr-agent`/`apps/hrdr` for this plan, and a later split would revisit
  the embedded-asset/build layout chosen in Slice 1.
- **Rewriting the hub transport beyond the next protocol bump** (HTTP/TLS
  termination, reverse-proxy auth redesign, alternative transports) is out of
  scope unless an open decision above requires it; Slice 13 may still add
  authorization and confirmation policy within the existing Noise/HTTP
  architecture (decided: admin only, with confirmation and an audit log).
- **Server-side Markdown rendering** is not planned: the PWA renders with an
  ecosystem parser + sanitizer; the hub stores canonical entry content, not
  rendered HTML.
