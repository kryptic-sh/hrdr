# Full hub ↔ TUI parity

Status: **in progress** — Slice 1 (Svelte 5/Vite PWA migration, embedded build,
service worker, Vitest and Playwright E2E, CI freshness gate) and Slice 2
(sanitized GFM Markdown, per-entry cache, quiet streaming parses, windowed
transcripts, bounded retention and benchmark) shipped 2026-12-20 and are
recorded in [hub.md](../hub.md). Slice 6a-1 (minimal view-only child wire)
shipped 2026-12-20; 6a-2 TUI forwarding is deleted by
[agent-seam](agent-seam.md) slice 5.1; 6a-3 (PWA child transcript, selector and
view-only child view) shipped 2027-01-02. Remaining slices are below; the owner
decisions are at the end of the plan.

**Hub on the session seam (owner, 2026-12-26).** [agent-seam](agent-seam.md)
replaces TUI forwarding with one `SessionService`/`SessionHandle` seam:
canonical stamped records with `AgentRef`, coalesced `State`, `Ask`/`AskClosed`
and `Disconnected`, carried in one breaking hub protocol bump (after v7). The
hub is a network stack and a `SessionClient`; it never hosts agent sessions.
Slices 3–5 (projection echoes, live state, stamps), 6a-2 TUI forwarding, most of
Slice 9 TUI backfill and Slice 12 TUI command forwarding are replaced by the
seam, host commands and the node client. Slice 16 is resolved: `hrdr run` is
ephemeral and unregistered; hub visibility comes from host processes running a
hub node client. Keep 9b, 10, 11, 13 (auth), 14, 15 (split into 15a–15c
below), 17.

The shipped hub work (recorded in [hub.md](../hub.md)) made `hrdr hub`
deployable: collision-free `hub_session_id` identities, fail-closed node
allowlists, hardened HTTP auth, a streaming PWA, protocol v5 (with minimal child
wire), replay/gap handling and graceful shutdown. This plan closes the remaining
gap between what the TUI shows/does and what the hub/PWA can show/do: durable
transcript storage, backfill, complete entry rendering, Markdown, sub-agent
transcripts, remote command execution and the live defect recorded in the
backlog ([hub transcript not backfilled](../backlog/hub-durable-history.md)).

The tree today (protocol v7, `HUB_PROTOCOL_VERSION = 7`, prologue `hrdr-hub-v7`,
command domain `hrdr-hub-command-v7`; the variant lists below were checked
against the tree on 2027-01-02):

- `HubEvent` has `UserMessage`, `TextDelta`, `ReasoningDelta`, `ToolStart`,
  `ToolOutput`, `ToolEnd`, `Notice`, `StatusUpdate`, `AskPrompt`, `AskQueue`,
  `TurnStart`, `TurnEnd`, `Usage`. `HubCommand` has `Prompt`, `Cancel`,
  `AskReply`. Serde uses `deny_unknown_fields`, so adding variants or fields is
  a wire break and needs the next protocol version bump (v8).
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
  `AgentEvent` values plus `Start`/`Error`/`End` framing;
  `Record::as_transcript` folds them through `apply_event`). Frontend display
  chrome pushed through `App::push_entry` — `Header`, `Stats`, `Diff`,
  welcome/refusal/cancel/error notices and similar — is not persisted:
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
`HubEvent` projection are gone. One breaking bump after v7 carries canonical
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
([agent-seam](agent-seam.md) slice 5.1, with the list push stream in slice 5.3).

### Slice 6 — Sub-agent transcripts and identity

**Status: partially implemented / not done (2027-01-02).** Owner decision 4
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
  tree is now at v7 (v6 added the queued-prompt status field, v7 the open
  ask-queue event).
- **6a-2 (deleted, 2026-12-26):** TUI forwarding is replaced by the host's
  all-agent `Record` stream with `AgentRef` and durable `SubagentId`
  ([agent-seam](agent-seam.md) slice 5.1). Child register/retire is driven by
  host `SessionSnapshot.subagents`, not `task#N` registry keys.
- **6a-3 (landed 2027-01-02):** PWA sub-agent transcript/child selector UI
  (`docs/hub.md`, "Sub-agent transcripts"): a child session nests under its
  parent's sidebar row, named by `child_label`, and the selector above the
  transcript switches between the main transcript and each child without mixing
  them; a child view is read only.

What is left needs the hub durable store and Slices 7–9: restored/finished
durable child history and its backfill. Child sessions, their transcripts and
live state are already in the protocol, `/api/sessions` and the SSE replay ring.
The seam's host streams every agent's records, so child events no longer need
registry forwarding.

- Model sub-agents as child transcripts under their owning hub session with the
  durable `SubagentId`, parent pointer and display label, with sub-agent entries
  and live state in the durable store.
- Derive child register/retire and events from the host's
  `SessionSnapshot.subagents` and `Record` frames; include restored/finished
  retained runs and their durable transcripts, preserving parent/child ownership
  and retention.
- Backfill restored finished sub-agent history into the PWA child view.
- Tests: restored finished sub-agent history backfills; released/evicted runs
  follow retention; authorization and capability checks for child routes.

**Done when** every sub-agent transcript is readable through the hub with stable
identity, parent linkage and retention, and appears in the PWA alongside the
main transcript.

**Open decision:** restored/finished child history and backfill remain in Slices
7/8/9 (remote sub-agent prompt/cancel control stays deferred, view-only since
2026-12-20).

### Slice 7 — Durable hub store (`hrdr hub --state-dir`)

The hub must retain transcripts when the PWA was closed and across hub restarts.

**Landed (2027-01-02):** the state root and the write path. `--state-dir` /
`$HRDR_HUB_STATE_DIR` / `[hub] state_dir` (default `$XDG_DATA_HOME/hrdr`,
absolute and writable or refused) is wired through `HubServerConfig` and the
CLI, and `hrdr hub` writes each node session's `SessionState` snapshot and
append-only transcript into its node partition through `SessionStore::for_node`
— the shared session format, one writer thread, a storage failure logged rather
than stopping the live stream, owner-only dir and files on Unix. Documented and
tested in `docs/hub.md` ("Durable store") and
`crates/hrdr-agent/src/hub/server/tests/durable.rs`. **Remaining in this
slice:** the retention numbers and their bounds, pruning with visible cleanup
and metrics, and the hub-only `<state-dir>/hub/` state. Reading the store back
is Slice 8.

**Scope:** the node-partitioned format is owned by
[transcript-core](transcript-core.md) Slice 5, and the store is built, with its
behaviour and Done, in [agent-seam](agent-seam.md) slice 5.2. This slice keeps
only what is its own:

- Hub-only state under `<state-dir>/hub/` (anything the hub needs that is not a
  session file), never inside the node-partitioned session tree. Never persist
  secrets or raw credentials; keep logs and access logs free of prompt and tool
  content.
- Retention numbers: per-session and total bounds (entries, bytes, age,
  sessions), page size and pruning, with visible cleanup and metrics. This slice
  chooses them and names them in its tests.
- Owner-only permissions where the platform supports them (state the Windows
  coverage gap if ACLs are not implemented).
- Tests: retention eviction and each bound; permissions.

**Done when** hub-only state, the retention numbers and the permissions are
documented and tested.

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
  (unknown session 404; offline command 409) instead of relying only on the
  PWA’s local handling. The session-list push stream and the offline transition
  are [agent-seam](agent-seam.md) slice 5.3.
- Tests: pagination/cursor boundaries, auth failures, unknown/offline sessions,
  restart catch-up with no duplicates, concurrent subscribe-during-write,
  response caps and truncation markers.

**Done when** history/state/list APIs are durable and documented, SSE resumes
without duplicates across restarts, and offline/non-PWA semantics are explicit
and tested.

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

### Slice 9b — Open a hub-stored session in the TUI

**Decided (owner, 2026-12-26):** a TUI opens a session that the hub stores by
downloading it.

**Scope:** the TUI lists the hub's stored sessions, downloads the chosen one's
records, sub-agent transcripts included, in bounded pages through the history
API, and opens them as a local session.

**Rule:** the host's own copy is authoritative while that host has it, the hub's
copy otherwise. A downloaded copy is a new session that names its source.

**Depends:** Slices 8 and 9, [agent-seam](agent-seam.md) slice 4.2 and slice
5.2.

**Done when** a TUI on another machine opens a hub-stored session and continues
it as a new session that names its source; tests cover a source host that still
has the session (its copy is what arrives) and one that does not (the hub's
copy).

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
- Consume the session-list push stream from [agent-seam](agent-seam.md) slice
  5.3 (polling remains a fallback) so session additions, metadata changes and
  online/offline transitions update promptly.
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
([agent-seam](agent-seam.md) slices 4.4, 5.1 and 5.3). Host classification comes
from [input-queue](input-queue.md) slice 1 and execution from
[agent-seam](agent-seam.md) slice 4.4. Non-interactive command forms, captured
`!` output/result and server-side authorization and confirmation are
[agent-seam](agent-seam.md) slice 5.3 with Slice 13's classification policy.

### Slice 13 — Command classification, authorization policy and confirmation

- Classify every command exposed remotely: safe/read-only informational,
  mutating but non-destructive, destructive/session-changing, shell-equivalent
  (`!`/`:!`), and local-only/refused. Publish the classification in one place
  and derive API/PWA handling from it.
- Define and enforce the remote authorization model on the hub (not just the
  TUI): who may connect/read history/send prompts/cancel/run shell commands/
  change models or sessions. At minimum, keep the existing documented
  shell-equivalence of bearer/Tailscale admin control; the remote model is admin
  only, with confirmation and an audit log (decision 2). Enforce capabilities
  and auth server-side before dispatch.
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

### Slice 15 — Attachments from the PWA

**Decided:** the hub and PWA support image and document attachments end to end
(owner requirement, 2026-12-20), with no reading of files on the hub's machine
(owner, 2026-12-26; decision 5). [images](images.md) defines TUI attachment
input; this slice designs the remote side.

Sub-slices, each landing on its own with its own tests: **15a** hub upload API,
staging store and host delivery; **15b** PWA composer (pick, capture, paste,
progress, retry, chips); **15c** transcript rendering, history reads and
lifecycle. The rules below are shared by all three.

#### What the tree has today (verified 2027-01-01)

- **The store.** `crates/hrdr-agent/src/attachment_store.rs` keeps a session
  directory's attachment bytes content-addressed in
  `<session-dir>/blobs/<sha256>` (64 lowercase hex, the `is_blob_name` gate),
  with `AttachmentRef { filename, media_type, len, sha256 }`, `write_blobs`,
  `resolve_attachments` (a `Missing` / `Corrupt` / `Unreadable` / `Invalid`
  `AttachmentLoss`), `sweep_blobs` and the cross-process `lock_blob_store`. It
  belongs to a session directory, and the host is its writer.
- **The media rules.** `hrdr_llm::media` is the one gate: `MediaType` (`Jpeg`,
  `Png`, `Gif`, `Webp`, `Pdf`), `MediaType::sniff` by magic bytes,
  `Attachment::new(bytes, media_type, filename)` (re-sniffs),
  `check_attachments(model, accepts, messages, max_attachment_bytes)` (user role
  only), whose caps are the per-attachment ceiling from `per_attachment_limit`
  (`DEFAULT_MAX_IMAGE_BASE64_BYTES` for an image, `MAX_REQUEST_BASE64_BYTES` for
  a PDF, or the configured `max_attachment_bytes`), the per-request image cap
  `MAX_IMAGES_PER_REQUEST` and total encoded cap `MAX_REQUEST_BASE64_BYTES`,
  plus the per-model modality gate `catalog::input_modalities_cached`. The raw
  ceiling `MAX_ATTACHMENT_RAW_BYTES` is the attach reader `read_attach_media`'s
  (`crates/hrdr-tools/src/attach.rs`), not `check_attachments`'. Those caps
  apply to an assembled request, and the hub has no attachment path at all yet.
- **The seam.** `SessionCommand::Submit { to: AgentRef, steer: Steer }`
  (`crates/hrdr-agent/src/session_host/types.rs`) carries
  `Steer { sent, display, attachments: Vec<hrdr_llm::media::Attachment> }`
  (`crates/hrdr-agent/src/events.rs`, with `with_labelled_attachments`). The
  host's submit function reaches `MessageRouter::send` once
  [messaging-router](messaging-router.md) slice 1 has landed. The session-owner
  IPC refuses `Steer.attachments` outright
  (`crates/hrdr-agent/src/session_host/ipc.rs`), so a hub node client that
  reached the host over that IPC could not deliver them.
- **The hub wire and HTTP surface.** `HUB_PROTOCOL_VERSION = 7`,
  `deny_unknown_fields` on every frame, event and command,
  `HubCommand::Prompt { text }` with no attachment field, `HubFrame` with no
  bulk or binary frame, caps `HUB_FRAME_MAX_BYTES` (2 MiB) and
  `HUB_EVENT_MAX_BYTES` (256 KiB). HTTP routes (`match_route` in
  `hub/server/http.rs`) are GET-only for the static shell, `/api/auth`
  (`{ "mode": … }`), `/api/health`, `/api/sessions` and the SSE stream
  `GET /api/sessions/<id>/stream`, and POST-only for
  `/api/sessions/<id>/{prompt,cancel,ask/<req>}`; bearer/Tailscale auth is
  checked before method and body; POST bodies are capped at
  `HUB_HTTP_BODY_MAX_BYTES` (1 MiB, `hub/server/http_util.rs`);
  `dispatch_http_command` answers 404 unknown session, 403 child session
  (view-only), 409 offline and enforces `HubCapabilities`, and the prompt route
  answers an empty `text` with 400 `text must not be empty`.
- **The PWA.** `crates/hrdr-agent/web/hub/src/App.svelte` posts `{ text }` to
  `/api/sessions/<id>/prompt` (`sendPrompt`), adds an optimistic
  `{ type: "user", text, commandNote }` item, keeps one text draft per session
  (`src/lib/drafts.js`) and sends every request through `apiFetch` (bearer
  header; 401 surfaces the sign-in prompt). The composer is one `textarea` and a
  Send button: no file input, no paste handling, no chips. `HUB_PWA_CSP`
  (`crates/hrdr-agent/src/hub/server/pwa.rs`) is `img-src 'self'`, so a `blob:`
  preview or thumbnail URL is refused as the policy stands.
- **The transcript.** `hrdr_transcript::Record::Steered { text }` (and
  `Start { prompt, .. }`) carry no attachment metadata, so a durable record of a
  message does not say which attachments it had. The hub still has no
  `--state-dir`, no durable store, no history route and no attachment bytes.

#### Design (shared by 15a–15c)

- **Reference, never bytes.** An attachment on the hub wire, in a prompt body
  and in a transcript record is exactly `{ filename, media_type, len, sha256 }`
  — the four fields `AttachmentRef` already stores. No base64, no raw bytes, and
  never a path inside transcript JSON or an SSE frame.
- **Content-addressed staging on the hub.** Uploaded bytes go into hub-only
  state (`<state-dir>/hub/attachments/<sha256>`, owner-only, the same 64-hex
  naming and `write_atomic` as the session store) — never into a node's session
  directory, never by reading a path. The hub computes the digest from the bytes
  it received; a client-supplied digest is checked, not trusted.
- **One media gate.** The upload route, the host and the model all call the same
  `hrdr_llm::media` functions: sniff the bytes with `MediaType::sniff`, require
  the declared media type to match, rebuild with `Attachment::new`, and let
  `check_attachments` refuse per model modality and per-attachment ceiling at
  the model boundary — a refusal is surfaced to the PWA, never swallowed.
- **Delivery is the hub→node link, not the hub's filesystem.** The hub sends the
  bytes to the node over the authenticated Noise IK link in bounded chunks (the
  framing shape `crates/hrdr-agent/src/messaging/attachments.rs`'s
  `SignedAttachmentChunk` already uses, sized under `HUB_FRAME_MAX_BYTES`); the
  node reassembles, verifies `len` and `sha256`, and hands the host
  `Steer.attachments`. The host writes the permanent blob into the session's own
  `blobs/` through `attachment_store` (it is the sole session writer). The hub's
  copy is a staging cache with a TTL, not the record.
- **Protocol version.** The upload and download HTTP routes add no Noise wire
  change. Carrying references on a prompt does: `HubCommand::Prompt` gains them
  in the seam's next breaking bump ([agent-seam](agent-seam.md) slice 5.1),
  never as a field on the current version — `deny_unknown_fields` makes that a
  wire break by definition, which is why each bump carries only what it was cut
  for (v6 the queued-prompt status field, v7 the open ask-queue event). If 5.1
  lands without prompt attachments, 15a adds the field inside that same bump; a
  second bump is not planned. Bulk delivery is a new frame family (`HubFrame`
  attachment begin / chunk / end and the node's per-attachment ack), never a
  field stretched past `HUB_EVENT_MAX_BYTES`.
- **Limits, named once.** `HUB_UPLOAD_MAX_BYTES` (per file, raw bytes),
  `HUB_UPLOAD_MAX_FILES` (per prompt), `HUB_UPLOAD_MAX_TOTAL_BYTES` (per session
  staging) and `HUB_UPLOAD_TTL_SECS` (staging sweep). The hub publishes them in
  `/api/auth` so the PWA can refuse early; the server enforces each on its own,
  and the host's `max_attachment_bytes` and modality check still apply after it.
  A large body gets a per-route cap: the upload route does not raise
  `HUB_HTTP_BODY_MAX_BYTES` for any other POST.
- **Security.** Every route is bearer/Tailscale authenticated exactly like the
  existing `/api/*` routes. Filenames are display labels only — directory
  components and control characters stripped, length-bounded, never joined to a
  path. Only a 64-hex digest names a file on disk. Thumbnails and previews are
  fetched from the hub with the bearer header and shown as `blob:` URLs, so
  `HUB_PWA_CSP` gains `blob:` for `img-src` and nothing else (no `data:`, no
  inline HTML, no external origin). Access logs and audit lines record counts,
  byte sizes and digests, never content or bytes.

#### Slice 15a — Hub upload API, staging store and host delivery

- `POST /api/sessions/<hub_session_id>/attachments`: authenticated; the body is
  the raw bytes, `Content-Type` is the declared media type and the filename
  rides in an `X-Hrdr-Filename` header (percent-encoded UTF-8, sanitized on the
  server as a display label). The body is read incrementally and aborted at the
  route's cap rather than trusting `Content-Length`; answers 200
  `{ "attachment": { filename, media_type, len, sha256 } }`, 400, 401, 403
  view-only child session, 404 unknown session, 409 offline (consistent with the
  prompt route — the PWA keeps the local file and retries), 413 over
  `HUB_UPLOAD_MAX_BYTES`, 415 unsupported media type, 422 declared type
  disagreeing with the sniffed bytes. Its 404/403/409 session lookup is the one
  `dispatch_http_command` does inline (`hub/server/http.rs`), factored out for
  the upload route; a child session is refused here because uploading is a
  mutation, as prompt/cancel/ask are. The filename header is a display label
  only: it is reduced to its final path component and never opened, joined or
  stat'ed.
- `GET /api/sessions/<hub_session_id>/attachments/<sha256>`: authenticated,
  serves a staging blob with its sniffed content type,
  `X-Content-Type-Options: nosniff`, `Content-Disposition` (inline for images,
  attachment for PDFs, sanitized filename) and a bounded private cache lifetime;
  only a 64-hex digest reaches the filesystem (400 otherwise, before any stat).
  A child session is **readable** here just as it is on
  `GET /api/sessions/<id>/stream`: a child session is a view-only transcript
  stream (`protocol.rs`), and Slice 6's child history plus 15c's read-only child
  rendering need the thumbnails — so the upload route is the only attachment
  route that answers 403 for a child.
- Hub staging store (new module under `crates/hrdr-agent/src/hub/server/`):
  content-addressed writes through `write_atomic`, `HUB_UPLOAD_TTL_SECS`
  sweeping on the `sweep_blobs` pattern, orphan cleanup for an upload no prompt
  ever referenced, the per-session budget, and the same 64-hex digest gate as
  `attachment_store`.
- Prompt submission carries the references: `PromptRequest` gains
  `attachments: Vec<AttachmentRef>` (`default` empty, `deny_unknown_fields`
  kept); the route checks every digest is staged and within the caps;
  `HubCommand::Prompt` gains the same list in the next bump. The prompt route
  **admits an empty `text` when `attachments` is non-empty** — today it answers
  400 `text must not be empty` (`hub/server/http.rs`) and that refusal stays for
  empty text with no attachments — so the route's emptiness check becomes
  text-empty _and_ attachments-empty.
- Hub→node bulk delivery in the next bump: bounded `HubFrame` variants for
  attachment begin / chunk / end and the node's per-attachment ack, chunked well
  under `HUB_FRAME_MAX_BYTES`; node-side reassembly verifying `len` and `sha256`
  with a bounded, TTL-evicting reassembler (the `messaging::attachments`
  pattern). A failed verification acks an error and the hub refuses the prompt
  instead of delivering it. The node client must be in-process in the host
  (agent-seam 5.1/5.3), not on `session_host/ipc.rs`, which refuses attachments
  today.
- The host builds `Steer::with_labelled_attachments` and submits
  `SessionCommand::Submit { to: AgentRef::Main, steer }`; the router's
  `check_attachments`/modality refusal ([messaging-router](messaging-router.md)
  slice 3) is returned to the PWA as a refusal with its reason, not a silent
  drop. The host saves the blobs into the session's `blobs/` on its normal save.

**Files (15a):**
`crates/hrdr-agent/src/hub/server/{http.rs,http_util.rs,state.rs}` (the routes,
the per-route body cap, the `/api/auth` limits), a new hub attachment staging
module under `crates/hrdr-agent/src/hub/server/`,
`crates/hrdr-agent/src/hub/{protocol.rs,client.rs,client/*}` (the prompt
references, the bulk frames, the node-side reassembler),
`crates/hrdr-agent/src/hub/server/config.rs` (`HubServerConfig` gains the upload
knobs) with the hub flags in `apps/hrdr/src/hub_cli.rs`, the host-side node
client's command handler and its `SessionCommand::Submit` hand-off
(`crates/hrdr-agent/src/hub/client.rs`, `crates/hrdr-agent/src/session_host/`),
`crates/hrdr-agent/src/hub/server/tests/` (route and wire tests), `docs/hub.md`.

**Tests (15a).**

- Route tests: 401 without auth (bearer and Tailscale denial); 405 on the wrong
  method; 413 at `HUB_UPLOAD_MAX_BYTES + 1` and 200 at the cap; 415 for
  `image/svg+xml`, `text/plain`, `application/octet-stream`; 422 when
  `Content-Type` says `image/png` over JPEG bytes; 403 for a view-only child
  session on the upload route (the session lookup `dispatch_http_command` does
  inline), and **200** for the same child session on the download route
  (readable like its stream, so child history can render its thumbnails); 404
  unknown session and 409 offline; filename sanitization (`../../x.png`, `C:\x`,
  control characters, an over-long name) with a path-like `X-Hrdr-Filename`
  creating nothing on disk (the staging directory holds only the 64-hex blob);
  server-computed digest and `len`; two identical uploads store one blob; the
  TTL sweep removes an unreferenced expired blob and spares a referenced one and
  one inside the grace window; the per-session budget refuses the next upload; a
  non-hex digest on the download route is 400 with no filesystem access.
- Prompt route tests: an attachment-only prompt (empty `text`) is accepted and
  dispatched; empty `text` with no attachments still answers 400
  `text must not be empty`; a prompt body carrying an unknown field — including
  a path-like `"path": "/etc/passwd"` or a `"bytes"` field — is refused with 400
  by `deny_unknown_fields`; a reference whose digest is not staged is refused;
  the attachment count and total bytes over the caps are refused.
- Wire/store tests: a prompt JSON carrying a reference holds the four fields and
  no bytes and no path; the bulk frames round-trip at chunk boundaries; a
  corrupt chunk, wrong `len`, wrong `sha256` and an over-cap attachment are each
  refused; a prompt with an upload that went offline mid-upload is not
  delivered; the prompt reaches `SessionCommand::Submit` with the bytes in
  `Steer.attachments` and the labelled text; a text-only model's refusal comes
  back as a route error; the serialized record/SSE frame for an attachment
  prompt contains no base64 and no hub filesystem path.

**Depends:** [agent-seam](agent-seam.md) slice 5.1 (the seam's wire and the node
client as `SessionClient`) and slice 5.3 (remote commands reach the host as
`SessionCommand::Submit`); [transcript-core](transcript-core.md) Slice 5 through
agent-seam 5.2 (`--state-dir` for the hub-only staging root);
[messaging-router](messaging-router.md) slice 3 (attachments on in-session
messages with the recipient model's check at the router — its read-sandbox check
is about a sender's filesystem path, and an upload has none, the bytes arriving
over HTTP); and Slice 13's authorization policy for the upload route.

**Done when** an authenticated upload within the limits is submitted with a
prompt, reaches the host's `Steer.attachments` with its bytes verified, is
refused with a clear error at every cap and per-model check, and the staging
store and its cleanup are tested.

#### Slice 15b — PWA composer: pick, capture, paste, progress, retry, chips

- Composer attachment row in `App.svelte`:
  - a file picker
    (`<input type="file" multiple accept="image/png,image/jpeg,image/gif,image/webp,application/pdf">`);
  - a camera button
    (`<input type="file" accept="image/*" capture="environment">`) shown only
    where the platform supports capture, falling back to the picker;
  - clipboard image paste on the `textarea` (`paste` → `clipboardData.files`, a
    screenshot arriving as `image/png`);
  - drag-and-drop on desktop.
- Client-side eligibility before any request: media type, count
  (`HUB_UPLOAD_MAX_FILES`), size (`HUB_UPLOAD_MAX_BYTES`) and the accepted type
  list, read from `/api/auth`'s new `upload` block, with a clear local refusal.
- Per-file upload on pick through `XMLHttpRequest` (`upload.onprogress` for the
  bar; `apiFetch` has no upload progress), one in-flight request per file,
  Cancel (abort), whole-file Retry (no resume protocol), Remove before send. A
  chip shows a local object-URL thumbnail (revoked on remove or send), filename,
  size and state (uploading with percent / uploaded / failed with its reason /
  cancelled).
- Send: the prompt POST body gains `{ text, attachments: [ref, …] }`; text may
  be empty when at least one attachment is uploaded (matching the TUI, which
  sends with pending attachments and no text); Send is disabled while an upload
  is in flight or after a failed one; a successful send clears the chips under
  the same edit-revision rule the text draft uses, and a failed send keeps them;
  the optimistic user bubble shows the chips until the stream's own entry
  replaces it.
- States: offline session (chips kept, upload refused with the existing offline
  toast); 401 (sign-in prompt, chips kept); 413/415/422/409 (chip marked failed
  with the server's message, Retry offered); upload in flight across a session
  switch stays with the session it was started for; a reload drops the chips
  (in-memory only, no IndexedDB persistence).
- Mobile: at least 44 px touch targets for the new buttons and chip remove,
  safe-area padding in `composer-wrap`, chips scrolling horizontally without
  widening the page, the picker and camera buttons in `composer-left`, focus
  returning to the `textarea` after a pick where the platform allows.
- CSP: `HUB_PWA_CSP` `img-src` gains `blob:` for local previews (and 15c's
  authenticated thumbnails); `object-src 'none'` and the `data:` refusal stay.

**Files:** `crates/hrdr-agent/web/hub/src/App.svelte`, a new
`crates/hrdr-agent/web/hub/src/lib/attachments.js` (eligibility, upload with
progress, chip state), `crates/hrdr-agent/web/hub/src/app.css`,
`crates/hrdr-agent/src/hub/server/pwa.rs` (`HUB_PWA_CSP` `img-src` gains
`blob:`), `crates/hrdr-agent/web/hub/tests/*` (Vitest) and
`crates/hrdr-agent/web/hub/tests/e2e/hub-pwa.spec.js` (Playwright).

**Tests (15b).**

- Vitest component and lib tests: picker `accept`/`multiple`, camera input
  `capture`, paste of a `clipboardData.files` image, drop; over-count and
  over-size refusal before any request; XHR progress updates the chip and 200
  completes it; abort cancels and marks cancelled; 413/415/422/409/401 each mark
  the chip failed with the server's message and keep it removable; Retry
  re-uploads the same file; Send disabled while uploading or failed and enabled
  with an attachment and empty text; the prompt POST carries the refs; success
  clears the chips and failure keeps them; the optimistic bubble shows the
  chips; each session keeps its own chips; object URLs are revoked.
- Playwright headless-Chromium E2E in `tests/e2e/hub-pwa.spec.js` against mocked
  `/api/**` handlers, the pattern that spec file already uses (Playwright serves
  the static `dist/` with `scripts/serve-dist.mjs` and mocks every API call with
  `page.route`): add upload (`POST …/attachments`, 200 with the reference;
  413/415/422 failures) and download handlers, then pick a PNG with
  `setInputFiles`, watch progress reach uploaded, send, and see the attachment
  in the transcript; a PDF upload shows a label rather than a thumbnail; an
  unauthorized upload shows the sign-in prompt; the computed touch-target size
  is at least 44 px. Real browser E2E against a running hub stays Slice 17's
  expansion of the E2E gate; the hub-side behaviour those flows need (the upload
  reaching the host and the model, the hub serving the bytes) is asserted by
  15a's Rust route and wire tests and the Rust hub integration test below.
- Rust hub integration tests (`crates/hrdr-agent/src/hub/server/tests/`): an
  upload through the real HTTP route followed by a prompt through the real
  node-client path reaches the host as `SessionCommand::Submit` with the bytes
  in `Steer.attachments` (the model stand-in records what it got), and the
  downloaded bytes match the SHA-256 the upload answered.

**Depends:** 15a (the routes and the `/api/auth` limits).

**Done when** an image from the file picker, the camera (where supported), the
clipboard and drag-and-drop uploads from the composer with progress, cancel,
retry, preview chips and remove, and an image and a PDF reach the model with an
empty-text send working, with the tests above green.

#### Slice 15c — Transcript rendering, history reads and lifecycle

- **Canonical metadata on the record.** `hrdr_transcript::Record::Steered` (and
  the prompt's `Start`) gains an optional attachment list of the same four
  reference fields — `{ filename, media_type, len, sha256 }`, no bytes, no path
  — folded into the entry model so the TUI, the hub history route and the PWA
  read one shape. The field is [transcript-core](transcript-core.md) Slice 5's,
  added on top of Slice 2d's landed durable record fields (2d did not add it);
  this slice consumes it and adds no hub-only record.
- **Live transcript.** The hub's live stream carries the same canonical `Record`
  frames (agent-seam 5.1), so the reference reaches the PWA live as well as in
  history, and the PWA renders an attachment block under the user entry: an
  image thumbnail, a labelled chip for a PDF, size and a download link.
  Read-only: no remove or retry on a rendered entry; the composer's chips are
  the only place attachments are added or removed.
- **History.** The history API (Slice 8) includes the references on the record
  and the PWA renders historical entries the same way, read-only. Thumbnails
  come from `GET /api/sessions/<id>/attachments/<sha256>` fetched with the
  bearer header and shown as a `blob:` URL; a missing or corrupt blob (the
  `AttachmentLoss` cases) renders an explicit "attachment not available" chip
  rather than an empty frame, and a record from before attachments existed
  renders nothing extra.
- **Bytes for history.** The durable copy lives in the session tree's `blobs/`
  (`attachment_store`), read through the hub store's session directory; while
  the host's session is authoritative and reachable the hub may fetch it on
  demand (agent-seam 5.2) — the request names a digest, never a path.
- **Lifecycle and cleanup.** A staging entry is kept while a prompt references
  it, then until its TTL (so a retry still finds it); a sweep removes
  unreferenced, expired and over-budget blobs, sparing anything referenced by a
  stored record or inside the grace window. The host's session blob store keeps
  its own sweep (`collect_blob_garbage` / `sweep_blobs`), so a purged session's
  attachments are collected while a digest shared by two sessions survives.
  Counts, bytes and sweep results go to the hub's log and metrics lines, never
  content.
- **Security recheck.** The Design's security rules are asserted on both the
  live and the history path: a `sha256` that is not 64 lowercase hex never
  reaches the filesystem, no Markdown path can render an attachment as HTML, and
  no attachment byte or hub path appears in a record or SSE frame.
- **Resume and restore.** A session resumed or restored from its durable
  transcript — in the TUI, or read back through the hub after a hub restart —
  renders its attachments from the durable `blobs/` beside the session, with no
  staging copy and no re-upload; a blob missing on restore keeps the
  `AttachmentLoss` reporting and the "not available" chip.

**Files:** `crates/hrdr-transcript/src/{record.rs,transcript.rs}` and the
WASM-facing types (`crates/hrdr-transcript-wasm/`), the hub history route and
store (`crates/hrdr-agent/src/hub/server/` and
`crates/hrdr-agent/src/hub/server/tests/`), the PWA entry renderer
(`crates/hrdr-agent/web/hub/src/lib/*`, `App.svelte`,
`tests/e2e/hub-pwa.spec.js`), `docs/hub.md`.

**Tests (15c).**

- `hrdr-transcript`: a `Steered` record with attachment references round-trips
  through JSON, folds into the entry model and is covered by the golden
  fixtures; a record without the field folds exactly as before
  (`golden_records.jsonl` unchanged for old files).
- Hub (`crates/hrdr-agent/src/hub/server/tests/`): history returns the
  references and never a path or bytes; the download route serves bytes only for
  a 64-hex digest with `nosniff` and the sniffed `Content-Type` (the hub serves
  the thumbnail bytes, the PWA never builds a `data:` URL); a missing blob is
  404 and surfaces as the "not available" state; a child session's attachment
  download is readable, as its stream is, so Slice 6's child history renders its
  thumbnails; the staging sweep and the session blob sweep each keep shared
  digests; a session restored from its durable transcript after a hub restart
  still reports its attachment references and serves their blobs.
- PWA: a user entry with an image reference renders a thumbnail from the `blob:`
  URL and a download link; a PDF renders a labelled chip and no `<img>`; a
  missing blob renders the unavailable chip; historical entries are read-only
  (no remove button); a malformed or oversized reference in a record renders
  safely.
- Playwright (mocked `/api/**`, the `hub-pwa.spec.js` pattern): pick and upload
  an attachment, send, reload the page with a mocked history response carrying
  the reference and a mocked attachment download, and the history entry shows
  the attachment read-only, fetched from the attachment route (`blob:` URL)
  rather than a `data:` URL. A reload against a running hub is Slice 17's E2E
  expansion.

**Depends:** 15a, 15b, Slice 8's history API,
[transcript-core](transcript-core.md) Slice 5 for the attachment-reference
record field (on top of Slice 2d's landed durable fields), and agent-seam 5.2
for reading the durable blobs.

**Done when** attachments show in live and historical transcripts with
thumbnails, labels and download links, read-only in history; missing blobs
report themselves; the staging and session blob sweeps and the limits are
tested.

#### Open owner decisions for Slice 15

- **Hub upload ceiling vs. a default host.** The hub's raw cap and the host's
  encoded-size ceiling are different numbers: `DEFAULT_MAX_IMAGE_BASE64_BYTES`
  is an _encoded_ size, so a raw upload at a 10 MB hub cap can be refused by a
  default-configured host. Options: (a) set the hub's default raw cap to the
  largest raw size that fits the default encoded ceiling so hub and a default
  host agree; (b) keep them independent and let the host's refusal surface in
  the PWA. Suggested: (a), with the hub cap still its own CLI/config knob for a
  host configured with a larger `max_attachment_bytes`.
- **Retry only, no resumable upload.** Whole-file retry (bounded by
  `HUB_UPLOAD_MAX_BYTES`) rather than a chunked/resumable upload protocol.
  Suggested: retry only; resumable uploads are not in this plan.
- **Camera capture button.** A separate `capture="environment"` input where the
  platform supports it (Android Chrome, iOS Safari), falling back to the file
  picker elsewhere. Suggested: yes, feature-detected.
- **Attachment chips across a reload.** In-memory only (a reload drops unsent
  chips) rather than persisting upload references in IndexedDB like the offline
  transcript cache (decision 6). Suggested: in-memory only.

**Done when** an image and a document uploaded from the PWA reach the model and
show in history, within the bounds, and are tested; an image and a PDF both work
end to end through 15a, 15b and 15c.

**Depends:** [agent-seam](agent-seam.md) slice 1's `SessionCommand::Submit` with
`Steer` attachments (done), slices 5.1 and 5.3 for the hub protocol bump (the
one carrying prompt attachment references and the bulk frame family) and remote
commands on the seam, slice 5.2 with [transcript-core](transcript-core.md) Slice
5 for the hub store, `--state-dir` staging root and the history API that renders
attachments read-only, [messaging-router](messaging-router.md) slice 3
(attachments on in-session messages, with the recipient model's media check at
the router; the sender's read-sandbox check has no path to check for an upload),
and Slice 13's authorization policy for the upload route. 15b depends on 15a;
15c depends on 15a, 15b, Slice 8 and [transcript-core](transcript-core.md) Slice
5's attachment-reference record field.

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

1. **Durable store root ([agent-seam](agent-seam.md) slice 5.2):** XDG data dir
   with `--state-dir`/ `HRDR_HUB_STATE_DIR` override and JSONL files. Slice 7
   chooses the retention bounds.
2. **Remote auth and confirmation (Slice 13):** admin only, with confirmation
   and an audit log.
3. **History across identity changes (Slice 9):** history moves with a renamed
   session.
4. **Reasoning stats (Slice 11):** provider reasoning tokens plus measured
   duration.
5. **Attachments and images (Slice 15):** bounded uploads from the PWA through
   the attachment store; no reading of files on the hub's machine.
6. **PWA offline cache (Slice 10):** IndexedDB with a size cap, cleared when the
   identity changes.
7. **Session-list stream and offline signalling ([agent-seam](agent-seam.md)
   slice 5.3):** one hub-wide SSE stream with an explicit online/offline frame.

Sub-agent control (Slice 6) was resolved 2026-12-20 as view-only; the headless
`hrdr run` hub client (Slice 16) is resolved as ephemeral and unregistered.

## Considered and deferred

- **Moving `hrdr hub` into its own project** was floated and deferred (“we can
  do it later”). It is not a slice here; the hub stays in
  `crates/hrdr-agent`/`apps/hrdr` for this plan, and a later split would revisit
  the embedded-asset/build layout chosen in Slice 1.
- **Rewriting the hub transport beyond the next protocol bump** (HTTP/TLS
  termination, reverse-proxy auth redesign, alternative transports) is out of
  scope unless a decision above requires it; Slice 13 may still add
  authorization and confirmation policy within the existing Noise/HTTP
  architecture (decided: admin only, with confirmation and an audit log).
- **Server-side Markdown rendering** is not planned: the PWA renders with an
  ecosystem parser + sanitizer; the hub stores canonical entry content, not
  rendered HTML.
