# hrdr backlog

**Open work only.** This file holds what was raised and not done: the work, what
it would take, a line or two of evidence (a symbol, a test, a sha), and any
decision waiting on the owner, with its options. Facts, measurements, decisions
already made, declined ideas, behaviour that surprised us and coverage gaps live
in the doc that owns the topic (index: [README.md](README.md)), linked from an
entry in one line. An entry that ships or closes is deleted, not annotated, and
a partly done entry is cut to what is left: `git log` is the history.

Conventions: symbol names, not line numbers. Peer-harness citations keep their
paths (clones at `~/Projects/harness/{codex,hermes-agent,opencode,pi}`).

---

## Queued follow-ups — 2026-12-20

- **Group thinking and tool calls into transcript sections in TUI and hub PWA.**
  Render one expandable activity section per run between actual chat outputs:
  consecutive thinking blocks **and** tool calls belong in the same section in
  original order, closed when the model emits normal assistant text; the next
  thinking/tool run starts a new section. Collapsed summary aggregates thinking
  time across every thought in the group and reports tool/file activity, e.g.
  `Thought for {thinking_time}, read {reads} files, edited {writes} files, called {tool_calls}`;
  expanded view renders all thoughts and tool calls in that section. Apply to
  both TUI and hub PWA transcripts with tests and plan/changelog updates.
  Current state to account for: TUI has `EntryKind::Reasoning { text, took_ms }`
  and `EntryKind::Tool { id, name, args, result, ok, done }`, but
  `group_absorbs` treats non-empty reasoning as a boundary so TUI alternates
  thought blocks and tool-only groups; `edit`/`replace` are always-full and
  excluded, and `tool_group_summary` counts tool calls rather than distinct
  files. Persisted `transcript_log::Record` carries reasoning text and tool
  args/results but no durations, so restored-session thinking time needs
  persisted timing metadata. Hub PWA currently receives `ReasoningDelta` and
  `ToolStart`/`ToolOutput`/`ToolEnd` and renders individual cards, with no
  grouping and no reasoning duration/end metadata on the wire or in hub history;
  add timing metadata so both live and reloaded hub views can match TUI
  aggregate thinking time, and add distinct-file counting (path extraction or
  structured tool metadata) if the summary counts files rather than calls.
  Implement this through the shared Rust transcript core in
  [plan 24](plan/24-transcript-core.md), not as separate TUI/PWA logic; the
  shared core also owns the view model used by future desktop/mobile hub
  renderers.
- **Shared transcript core across TUI, hub PWA and future hub renderers —
  plan 24.** Unify transcript behavior and structure in a pure Rust core
  consumed natively by the TUI and compiled to WebAssembly for the hub PWA (and
  future desktop/mobile hub UIs); only rendering and UI interaction stay
  bespoke. The core owns entry folding, stable ids, grouping (including
  thinking + tool activity sections), summary computation, timing/restoration,
  and view data; add a WASM build/embed/CSP/service-worker path and a cross-UI
  parity fixture gate so the seam cannot drift. The hub must also write/read
  durable transcripts through the same seam and produce the same session file
  tree and JSON session state / JSONL transcript records as regular TUI
  sessions; the hub protocol remains only sync/network transport, not a second
  durable format; see [plan 24](plan/24-transcript-core.md).
- **Hub PWA transcript initial load/render must be bounded by size, not turn
  count.** Load and render only the newest transcript entries within a
  transcript size budget (define the exact payload/render byte budget in Slice
  10; always include the newest entry even if it exceeds the budget), and
  lazy-load older entries from durable history when the user scrolls above the
  loaded transcript while preserving the scroll anchor. Update plan 21 Slice 10
  and its history/scroll tests; the earlier "last N turns" idea is replaced by a
  size budget.
- **Hub PWA image and document attachments must ship with hrdr file-attachment
  support.** [Plan 18](plan/18-images.md) adds pasted file paths as `@path`
  mentions and media `read` results; when that or a broader hrdr file-attachment
  implementation lands, plan 21 Slice 15 must ship hub/PWA image and document
  attachments end-to-end (file picker/drag/paste, bounded authenticated upload
  through the content-addressed store, provider modality/size gates, transcript
  and history rendering, storage cleanup and tests), not a text-only hub. Keep
  arbitrary hub-machine paths private; update plan 21 Slice 15 with this parity
  requirement.
- **Hub child-session follow-ups (plan 21 Slice 6).** Remaining after 6a-1
  wire/server/client: 6a-2 TUI forwarding of sub-agent registration/events/
  retire, 6a-3 PWA child transcript/selector UI showing sub-agent transcripts
  and status, restored/finished durable child history and backfill (plan 21
  Slices 7/8/9), and deferred sub-agent prompt/cancel control (currently
  view-only). Key each forwarded child by its session id, so the pane key and
  `task#N` are one number: `HubChildRegistration::child_id` is an opaque string
  the caller picks, and nothing outside `hub/` registers a child yet. The
  minimal child wire is v4 ahead of the full Slice 3 transcript-entry wire,
  which must extend v4 or bump the protocol again.
- **Switching sessions leaves background sub-agents running.**
  `App::apply_session` refuses `/resume` only while the main agent runs
  (`App::running`), and `App::adopt_state_inner` aborts no background task. A
  sub-agent from the session left keeps running: its spend goes into the adopted
  session's shared counter (`AgentRegistry` `cost_total`, which
  `seed_session_spend` has just set to the adopted total), and its report and
  pane outlive the switch. Read from code, not observed. Decision for the owner:
  abort them on a switch, refuse the switch while any run, or carry them with
  their own session (their own counter and transcript).
- **The main session's tail-first resume never skips anything.**
  `read_transcript_tail` counts `Record::Start` lines to find the newest turns,
  but only `delegation.rs` writes one; the main session's jsonl has none, so
  `prefix_end_offset` is always 0 and `Session::load_path_tail_first` folds the
  whole file. Found by reading only. A fix needs a turn boundary the main jsonl
  does carry (its `Steered` lines, or a `Start` per main turn); once it skips,
  `last_cost_before` reads the skipped prefix backward for the session's cost on
  every resume whose tail holds no `cost` line.
- **Speech-to-text and text-to-speech built into hrdr — parked 2026-12-20.**
  Parked at the user's request pending discussion; no code or dependencies
  added. The feature must live in hrdr's core speech subsystem and the hub
  inherits it by design (no hub-only implementation); TTS (plan 22) and STT
  (plan 23) share engine/model management and are separately implementable. See
  [plan 22](plan/22-text-to-speech.md) and [plan 23](plan/23-speech-to-text.md)
  (both draft). Verified research: TTS — **Kokoro-82M** (`hexgrad/Kokoro-82M`)
  has Apache-2.0 weights, 82M parameters, and v1.0 8 languages/54 voices; the
  Python reference (`hexgrad/kokoro`) uses `misaki` G2P and optionally
  `espeak-ng`; it is available through the Apache-2.0 `sherpa-onnx` Rust crate
  (2.0.4; Kokoro TTS examples) or ONNX Runtime (`ort`, MIT OR Apache-2.0;
  currently pre-release `2.0.0-rc.15`, no stable release), with Rust
  G2P/phonemization packaging still to verify; recommended fit. `espeak-ng` is
  GPLv3 (confirmed from its `COPYING`), so it must not be linked or bundled
  in-process: prefer pure-Rust/`misaki`/English-lexicon G2P for Kokoro, and if
  multilingual G2P needs espeak-ng use it only out-of-process as an explicitly
  separately installed external dependency (or an owner decision). **Piper**
  (`OHF-Voice/piper1-gpl`) has a GPL-3.0-or-later engine (avoid in-process
  linking/bundling in MIT hrdr; any external executable must be separately
  installed with owner approval); voice models carry per-voice `MODEL_CARD`
  dataset chains (common Lessac-derived voices restrict commercial
  use/redistribution), and `piper-rs` (MIT wrapper) still brings native
  piper/espeak licensing; `sherpa-onnx` can run VITS Piper-format voices but the
  voice license chain still applies. **Chatterbox** (`resemble-ai/chatterbox`)
  has an MIT repo but is heavier/Python-centric, not selected. STT —
  **whisper.cpp** is MIT, `whisper-rs` crate 0.16.0 Unlicense; offline
  multilingual CPU/GPU, chunked/VAD rather than native streaming; verify each
  model's weights terms. **sherpa-onnx** is Apache-2.0 toolkit + `sherpa-onnx`
  Rust crate 2.0.4, cross-platform x64/arm64 Linux/macOS/Windows; supports
  streaming/non-streaming ASR (Zipformer, Parakeet, Moonshine, SenseVoice,
  etc.), Kokoro TTS and Silero VAD; verify per-model weights licenses and
  validate first-build native-library download/static linking in CI. **Vosk** is
  Apache-2.0 toolkit + `vosk` crate 0.3.1 MIT wrapper, ~50 MB streaming models
  and 20+ languages; per-model licensing varies and accuracy is generally below
  Whisper/Parakeet. **Moonshine** code and streaming/English models are MIT,
  while legacy non-English non-streaming models use the non-commercial Community
  License; available via sherpa-onnx. **Silero VAD** is MIT endpointing
  (integrated in sherpa-onnx). Audio I/O candidates: `cpal` (Apache-2.0),
  `rodio` (MIT OR Apache-2.0), `rubato` (MIT OR Apache-2.0), `hound`
  (Apache-2.0); the PWA can use Web Audio/MediaRecorder. Suggested direction to
  discuss: local-first core speech subsystem with an engine abstraction —
  `sherpa-onnx` + Kokoro TTS, a per-language sherpa-onnx STT model (with
  `whisper-rs` as an alternative backend), and Silero VAD; avoid in-process GPL
  libraries (Piper engine, espeak-ng) and non-commercial weights; optional
  remote provider only if the owner wants it. Open decisions (summary; full
  options/trade-offs in each plan's Open decisions section): local-only vs
  optional remote STT/TTS providers; TTS backend/G2P packaging (including
  espeak-ng GPL policy) and STT backend/model/language set; model
  download/cache/size/license policy; TUI playback triggers/UX (including
  headless behavior) and capture UX/key bindings; hub/PWA audio transport
  (browser mic/speaker vs hub-host audio capture/playback); STT
  privacy/permissions/offline behavior; config/CLI naming; feature gating/crate
  boundary. Cross-platform/native-linking verification (including
  unavailable-device behavior) is tracked in the plans' closeout slices.
- **Grok (xAI) provider and CLI support.** Requested 2026-12-20: add Grok
  support to hrdr. Verified: no sanctioned third-party OAuth found for xAI
  inference APIs — xAI documents API-key auth (`XAI_API_KEY`), not an
  OpenAI/ChatGPT-style OAuth login. Grok Build CLI (`xai-org/grok-build`,
  Apache-2.0) has its own OAuth2/OIDC login (`auth.x.ai`, browser/device code)
  with a client id in its Apache-2.0 sources; documented OAuth applications are
  partner-only, require a client secret and exclude Grok Build CLI sign-in.
  Reusing the CLI client id or building OAuth without a documented xAI grant
  needs an explicit owner/legal decision, so do not implement OAuth now.
  Recommended path is a direct API-key provider plus an ACP preset: (1) built-in
  `xai` provider (alias `grok`) — endpoint `https://api.grok.com/v1` (confirm
  against `https://api.x.ai/v1` with a real key), `XAI_API_KEY`, reusing hrdr's
  OpenAI-compatible chat-completions path for
  streaming/tools/`reasoning_content`/usage, models.dev `xai` catalog and live
  `/v1/models`, no hardcoded default model or provider-wide effort default, and
  optional `prompt_cache_key` support for xAI hosts; key symbols
  `BUILTIN_PROVIDERS`, `builtin_provider`, `PROVIDER_ALIASES`,
  `ProviderName::is_builtin`/`catalog_key`/`auth_key`, and
  `login_provider_choices`. (2) Built-in ACP preset `grok-acp` running
  `grok agent stdio` (ACP v1 JSON-RPC; listed in the ACP registry/Zed catalog),
  reusing Grok Build's own `grok login`/`grok login --device-auth` or
  `XAI_API_KEY`. This requires adding a generic ACP `authenticate` handshake
  (hrdr never sends it today): proposed `AcpServerSpec.auth_methods` plus
  `ProviderConfig.auth_methods` allowlist, `AcpClient::authenticate`, and calls
  after `initialize()` in `ensure_acp_session` and `probe_acp_client`. Grok
  advertises `xai.api_key`, `cached_token`, `grok.com` and `oidc`; invoke a
  non-interactive allowlist (`["xai.api_key", "cached_token"]`) with headless
  `_meta`, set `GROK_DISABLE_AUTOUPDATER=1`, and fail clearly if none is
  advertised. Do not forward hrdr's stored `xai` key into the child env.
  Follow-ups: note Grok ACP's `_meta.grokShell.availableCommands` and unverified
  live-binary capabilities/platform behavior (Windows via PowerShell/WSL). Owner
  decisions: implement Grok like Antigravity/Claude — API-key provider for full
  API usage and the `grok-acp` preset for subscription usage (2026-12-20);
  canonical provider name `xai` with alias `grok`; endpoint
  `https://api.x.ai/v1`; `grok-acp` uses its own login (`grok login` / device
  auth, or `XAI_API_KEY` already in the environment) and hrdr never forwards its
  saved `xai` key; send `prompt_cache_key` on xAI requests; no hardcoded default
  model; and implement the xAI API on the Responses API now, generalising hrdr's
  Codex-only Responses backend, rather than shipping on Chat Completions first
  (2026-12-21).
- **Transcript-mining findings, 2026-12-20** (a read-only pass over all of
  `session-36.jsonl` and its 64 sub-agent transcripts; each cause read in the
  source):
- **The parent cannot see what a running sub-agent is doing.** A coder ran
  `gatr job` in the foreground behind another session's perf lock until its 1200
  s timeout; the main agent could only guess from file mtimes and the owner had
  to explain it. `task_output`/`task_list` were removed (605ce63);
  `running_tasks_hint` and the steer reply carry labels and ids only. Fix: add
  the current tool, its elapsed time and last output line to
  `running_tasks_hint` and the steer reply (or a read-only `agent_status`), and
  tell the prompt that a `gatr job` that may wait on a lock runs with
  `background: true`.
- **A foreground `shell` command is credited with a background command's write**
  (2026-12-21). The foreground path in `ShellTool` snapshots `tracked_sigs()`
  before and after its own run, so a file a concurrent background command wrote
  in that window is reported "modified by" the foreground command. Fix: record
  `ChangeCulprit::RanDuring` instead of `Ran` when any background command ran
  during the foreground window.
- **Minor:** the goal was re-`add`ed 17 times just to bump a "slice N/10"
  counter in its text (about 900 characters each) — a goal edit op or a cadence
  counter would avoid it.
- **Headless `hrdr run` drops background command reports (2026-12-20).** It
  exits with background `shell` commands still running, and their reports are
  lost: `wait_for_main_work` (`apps/hrdr/src/headless_messaging.rs`) waits only
  on sub-agent work (`has_active_subagent_work`). It should also wait on running
  background rows.
- **The agent seam is transport-agnostic (owner, 2026-12-20).** Everything a
  frontend does with an agent — commands in (prompts, slash commands, cancel,
  model switch, approvals/`ask` answers) and events out (the `AgentEvent`
  stream, state and usage) — goes through one agent interface carried by a
  transport. A local session uses an in-memory transport; the hub uses the hub
  protocol (TCP over the network with Noise IK + Ed25519 auth). The TUI and the
  hub PWA are then two clients of the same interface: nothing in the agent knows
  which one is attached, and nothing in either client reimplements agent logic.
  Whether it builds on the messaging seam's `Transport` / `InProcess` /
  `NetworkTransport` (`seam.rs`, plans 01/03), which no production path calls,
  is open: "Two message routers, or one over an `Address`" under "Behaviour
  decisions waiting on the owner". Today the TUI drives the agent directly
  (`Arc<Mutex<Agent>>`, `TurnMsg`, `CommandHost`) and the hub reaches it only
  through the TUI (`App::forward_agent_event_to_hub`, hub commands routed
  through TUI slash handling), which is why hub parity keeps needing per-event
  forwarding work. Goes with the typed input queue (both decide what a command
  is and how it queues), the transcript core and hub-as-network-stack rules in
  [plan 24](plan/24-transcript-core.md), and the seam review, which should size
  it into slices.
- **The messaging seam is transport-agnostic in fact, not only in type (owner,
  2026-12-20).** Main ↔ sub-agent (and sibling) messages use the in-memory
  transport; main ↔ main uses local IPC on one machine and the network transport
  across machines; the caller names an `Address` and one router picks the
  transport. Built instead: two routers (`crates/hrdr-agent/src/router.rs`) —
  in-session sends go through `Router` by `AgentId`, and `session_message`'s
  cross-session sends through `SessionRouter` by `SessionAddress`; whether that
  shape stands is the owner question "Two message routers, or one over an
  `Address`". Left: same-session sub-agent messages are text-only (sub-agent
  `session_message` with `target: "main"` or a sibling target rejects
  `attachments`, and `AgentRegistry::relay_subagent_to_main` carries no peer
  attachments); `session_rename`'s cross-session request and `hrdr __peer send`
  still pick their own transport. Fix: carry attachments on every route (or
  refuse them uniformly with one error), per
  [plan 26](plan/26-messaging-router.md). Shares its transports with the
  transport-agnostic agent seam (entry above).
- **Seam review findings, 2026-12-20** (read-only pass over every seam; each
  path read in the source, items 2, 4 and 6 re-checked on the tree):
- **Four hand-written copies of `AgentEvent`, and the hub gets a different
  order.** `transcript_log::Record::from_event`/`as_event` (session `.jsonl`),
  `App::forward_agent_event_to_hub` (`HubEvent`), `event_json`
  (`apps/hrdr/src/main.rs`, `hrdr run --json`) and the `apply_event` fold; field
  names drifted (`msg`/`message`/`text`, `chunk`/`text`, `steered`/`steer`).
  `record_event_on_entry` (`registry.rs`) holds a notice that lands
  mid-reasoning (`reasoning_open`, `pending_notices`) so a thought is not split,
  but only the registry log and `.jsonl` see that order — the hub gets the raw
  order. Fix: one shared transcript-event stage that every consumer reads, then
  one canonical serde event (`Record` = event + framing; `HubEvent` and
  `event_json` embed it). Goes in plan 24 Slice 2; the fold stays separate (its
  decline still holds).
- **Back-compat paths that break "no migration before 1.0".** `SessionState`'s
  hand-written `Deserialize` folding v1 sessions plus `provider_unset` and its
  TUI handling (`adopt_state`); the embedded-transcript fallback in
  `SessionState.transcript` / `Session::load_path_tail_first`; the legacy flat
  layout scanned by `list_sessions` and the sub-agent sweep (`session.rs`); the
  bespoke "old split provider/model keys" error (`legacy_error`,
  `agents_dir.rs`); the `session_message` `agent` argument ("Legacy
  cross-session selector", `session_tools.rs`); legacy `cancelled` goals
  (`goal.rs`); the raw-name fallback in `auth_store`. Fix: one deletion slice
  per item, with its migration tests.
- **`AgentEntry` still splits the model identity.** `AgentEntry.model: String`
  plus `provider: Option<String>` (`registry.rs`); production always fills
  `provider`, only tests pass `None`, and the TUI rebuilds the pair with
  `unwrap_or_default()`. `HubSessionRegistration` / `HubChildRegistration` carry
  separate `provider`/`model` strings. Fix: `AgentEntry.model: ModelRef` and one
  `model` string on the wire.
- **Run state split across overlapping fields.** `BackgroundTask`'s
  `done`/`cancelled`/`delivered` booleans (status derived), and
  `PersistedBackgroundTask.kind`/`command_type` as strings hand-mirroring
  `BackgroundKind`/`ShellCommandType`. Fix: enum-typed persisted kinds.
- **ACP tool calls carry backend shapes into the transcript.** `turn_loop` puts
  ACP `ToolCall.title` (free prose) into `ToolStart.name` and drops `kind`, so
  everything keyed on tool name (`tool_display`, `is_always_full_tool`, TUI
  group summaries) misreads ACP calls; ACP `SessionUpdate::Plan` replaces the
  whole todo list with positional ids outside the session counter
  (`acp_plan_entries_to_todos`; see [tools.md](tools.md), "Todo tools"). Fix:
  map ACP `kind` to a canonical tool category at the ACP boundary; `title` is
  the display label only.
- **`HubEvent::UserMessage` is dead.** Emitted only in `client.rs` tests; the
  PWA's `switch (ev.kind)` has no case and the TUI drops `Steered`. Goes with
  the canonical event above.
- **Steer naming outlives the steer variant.** Internal names still call a
  queued user message a steer: the `hrdr_agent::Steer` type, `into_steer`,
  `AgentEvent::Steered` and `Agent::drain_steering`. Two formats carry it:
  `hrdr run --json`'s `{"type":"steer"}` event (`event_json`) and the sub-agent
  transcript record `{"t":"steered"}` (`Record::Steered`). Waits on the owner:
  rename the two formats as a clean pre-1.0 break (old sub-agent transcripts
  stop loading) or keep them and rename only the code.
- **A submit racing a late `Done` can end the turn it started.** `RunGuard`
  clears `running` when the turn task ends, which is after it has sent
  `TurnMsg::Done` but before the TUI handles it. A message submitted in that
  window gets `Admitted::StartTurn` from `InputQueue::submit` and launches turn
  2 (replacing `turn_handle`); the stale `Done` then runs `end_turn`, marking
  turn 2 idle while it runs. Found by reading `RunGuard::drop` and the `Done`
  arm; not reproduced. Fix: tag `Done` with the turn's generation (as `RunGuard`
  does) and ignore a stale one, or have `submit` treat a turn whose `Done` is
  unhandled as busy.
- **`CommandHost::send_prompt`'s `show_as_user` branch is dead.** Every
  production call passes `false` (`/init` and `/grill-me` in
  `commands/dispatch.rs`, and the `send_goal_prompt` default); only the TUI's
  impl and test hosts handle `true`. Delete the flag, or give it a caller.
- **Provider-named replay fields in session JSON.** `persisted_messages` writes
  `anthropic_thinking_blocks` and `responses_reasoning_items`; fold into one
  tagged `provider_replay` enum, one variant per dialect (so cross-provider
  replay stays impossible). `AgentEvent::History(Arc<Vec<ChatMessage>>)` carries
  provider-shaped messages through the event seam only to trigger a TUI save —
  move it to an agent→store channel. Plan 24 / plan 28.
- **Hub transcript logic that belongs elsewhere** (the hub is only a network
  stack, plan 24): `HubEvent` is its own transcript schema; `bound_hub_event`
  truncates per field so hub history differs from the transcript;
  `HubServerState::record_event` injects a made-up `HubEvent::Notice` ("N
  event(s) did not reach the hub") beside the SSE `HubStreamControl::Gap`
  control frame; the replay ring doubles as history (`push_event`,
  `catch_up_from_state`, `summary`'s `event_count`); child metadata
  (`HubChildRegistration` label/provider/model/state, `HubSessionRecord`
  `child_label`/`children`, `derive_child_hub_session_id`) duplicates the
  session store. Plan 24 Slice 5 and plan 28 Slice 5.
- **Storage leaks for a future database backend:** `AgentRegistry` holds a
  concrete `TranscriptWriter = Arc<Mutex<TranscriptLog>>` attached by path;
  `BackfillSpec { path, end_offset }` / `read_transcript_prefix` /
  `TailTranscriptLoad.prefix_end_offset` are JSONL byte offsets, read by the TUI
  itself; `read_transcript_tail` budgets by turns where the hub needs size; file
  layout is rebuilt in `load_path_tail_first`, `Session::fork`,
  `resolve_transcript_path`, `inspect_transcript_retention`;
  `PersistedSubagentRun` keys runs by `transcript_dir: PathBuf` plus stem; four
  parallel event stores (`AgentEntry.events`, the `.jsonl`, the hub client
  replay, the hub server ring). Audited in
  [transcript-core.md](transcript-core.md#behaviour-inventory); plan 24 Slice 2.

## Priority order — decided 2026-12-20

**Bug fixes first, then refactors, then features** (owner, 2026-12-20). This
replaces the 2026-12-18 queue, which put features first; its items are kept in
tier 3 below. Each line names the entry that holds the detail. Keep every slice
small.

**Tier 1 — bugs, in this order:**

1. Hub live defect
   ([Hub PWA and remote-control gaps](#hub-pwa-and-remote-control-gaps--2026-12-20)):
   duplicate historical events after a hub restart or `Reset`. (The missing
   backfill on connect is fixed by the durable store in tier 2.)

**Tier 2 — refactors, in this order:**

1. [Plan 26](plan/26-messaging-router.md) — the messaging seam is
   transport-agnostic in fact: attachments on every transport.
2. [Plan 27](plan/27-input-queue.md) — slash commands that interact with the
   model or transcript go through one typed input queue with regular messages
   (entry: "Slash commands that interact with the model or transcript bypass the
   message queue…").
3. [Plan 28](plan/28-agent-seam.md) — the agent seam is transport-agnostic: one
   agent interface over an in-memory transport locally and the hub protocol
   remotely (sized by the seam review; goes with the typed input queue).
4. Shared transcript core across TUI, hub PWA and future hub renderers —
   [plan 24](plan/24-transcript-core.md), including the hub writing durable
   transcripts in the TUI's session format. This is what fixes the missing hub
   backfill on connect, offline cold selection and the dropped event kinds in
   TUI hub forwarding.
5. Group thinking and tool calls into transcript sections — built on the plan 24
   core, not as separate TUI/PWA logic.
6. Hub child-session follow-ups (plan 21 Slice 6: 6a-2 TUI forwarding, 6a-3 PWA
   child views, durable child history), aligned with the plan 24 core and
   storage slices.
7. [Plan 30](plan/30-ttyr-migration.md) — terminal migration from crossterm to
   `ttyr 0.3`; the Windows cursor flicker is re-checked on it.
8. Sub-agent visibility for the parent: current tool, elapsed time and last
   output in `running_tasks_hint` and the steer reply.
9. Delete the back-compat paths that break "no migration before 1.0" (one slice
   per path; entry under "Seam review findings").
10. `AgentEntry.model: ModelRef` and one model string on the hub wire; ACP tool
    calls mapped to canonical tool categories at the ACP boundary.

Larger refactors that stay below these until one of them is chosen: parse shell
commands instead of regex-matching them, and one permission evaluator in place
of four ([Peer comparison](peer-comparison.md#ideas-gated-on-a-trigger)).

11. **Backlog and docs follow infr's rules** (owner, 2026-12-20; source:
    `kryptic-sh/infr` `AGENTS.md` "How the docs are organized"). The rules are
    in hrdr's `AGENTS.md` and `docs/README.md`; left: deleting plans 04 and 05,
    which are shipped and still on disk (leftovers to the backlog, what they
    established to the owning doc). **Then the release** (owner, 2026-12-20).
    The next BCTP cut waits until tiers 1 and 2 have all landed — the owner
    confirmed that includes the thinking/tool grouping, the hub child-session
    follow-ups and the `ttyr` migration, so it carries every bug fix (the
    context-window fixes, the todo rework and the rest of tier 1) and every seam
    refactor (tier 2, plans 24–28 and the seam review's slices). After the cut,
    update the local install with `paru` (`hrdr-bin`, already the only install)
    without restarting the running session or hub (the owner restarts it).

**Tier 3 — features, after tiers 1 and 2** (order inside the tier is still the
2026-12-18 one where it set one):

- **First after the release** (owner, 2026-12-21): full ACP support for every
  ACP provider, and the planned Grok support over both ACP (`grok-acp`) and the
  API (`xai` provider) — see the Grok (xAI) entry under Queued follow-ups.
- **Then a full review of the provider seams** (owner, 2026-12-21): once Grok
  lands, review every provider path (API-key, OAuth/subscription, ACP presets,
  and providers planned but not yet supported) for duplicated code and for a
  structure every current and planned provider fits; larger changes get a plan.
- Vim mode UX ([details](#vim-mode--proper-support-requested-2026-10-18)).
- Durable session-scoped error/warning panel (`F2` + `/errors`)
  ([details](#older-open-items)).
- Native `gemini://` API-key provider.
- Hub remaining parity: bounded-by-size initial transcript with lazy load,
  remote slash/`!` command output, push session-list stream, reasoning stats
  without reasoning text, offline non-PWA stream behaviour, headless hub client
  decision, hub image/document attachments (with plan 18).
- Image and document input ([plan 18](plan/18-images.md)).
- Agent identity awareness; main-agent tool to switch a sub-agent's model;
  Command Code cache-auto.
- TUI: hover as a background change with a clickable scrollbar; generation stats
  without verbose; `/limit` for sub-agent caps; `/memories`; command-agnostic
  autocomplete.
- Parked for owner discussion: speech-to-text / text-to-speech (plans 22/23),
  `/buddy` (plan 17), image generation.

Not re-ranked: the open questions from reviews and audits and the
questions-for-the-owner index were checked by title only; their open items are
decisions or low-priority notes, not queued work.

## Hub PWA and remote-control gaps — 2026-12-20

Implementation order and open decisions are in
[plan 21](plan/21-hub-tui-parity.md). The items below are the still-open gaps,
with planned slices named where they address them; how the hub works today, and
its known limitations by design, are in [hub.md](hub.md). The plan's remaining
open decisions (storage root/bounds, remote auth model, history on identity
changes, sub-agent control, reasoning stats semantics, attachments, PWA offline
cache, SSE v4 wire shape, headless client scope) still need the owner's call
where noted.

- **The hub client's outbox evicts tool events behind streamed deltas.**
  `HubClient` keeps the last `HUB_REPLAY_CAPACITY` uploads to resend after a
  reconnect, counted per event, and the TUI sends a delta per token, so a hub
  link that drops during a long reply loses the events before its tail, tool
  calls among them (the hub reports "N event(s) did not reach the hub"). The
  hub's own replay ring folds delta runs (`HubSessionRecord::push_event` in
  `hub/server.rs`); the outbox cannot fold the same way without the hub
  accepting one upload for a range of producer `seq`s, which is a protocol
  change: decide whether it goes with the durable store's protocol work.
- **Hub transcript is not backfilled on connect (live defect).** A session
  connecting to `hrdr hub` sends only subsequent live events; the hub keeps a
  memory-only replay ring and drops records on restart, so a newly connected or
  reopened UI cannot read the prior transcript. Requires durable hub-side
  transcript storage, an idempotent/deduped backfill on connect, and offline
  reads. Planned in plan 21 Slices 7-10 (protocol v4, durable store, history API
  and TUI backfill).
- **TUI hub forwarding drops event kinds and sub-agent events.** The TUI's
  `App::forward_agent_event_to_hub` maps only text/reasoning/tools/notice/usage
  and drops `Steered`, `PeerDelivered`, `PeerRelayed`, `TodoUpdated` and
  `TurnDone` (`History` is mid-turn durability metadata, not a transcript
  entry); `Usage` drops `decode_ms`, cache tokens, `reasoning_tokens`,
  `cost_partial` and `rate_limits` (the latter quota/status data, not transcript
  parity); sub-agent events never reach the hub because only the main pane
  forwards. A tool call moved to the background by Ctrl+Enter settles through a
  `ToolEnd` recorded only on the registry and the jsonl
  (`AgentRegistry::record_parked_tool_end`), never forwarded, so its hub card
  never settles. The durable JSONL holds only the agent-event fold, not frontend
  display chrome (`Header`, `Stats`, `Diff`, frontend notices). Planned in plan
  21 Slices 3-6.
- **Remote slash and `!` command output is not captured remotely.** Hub prompts
  route through the TUI's slash/`!` handling, but output/errors land in local
  toasts/popups or detached background delivery instead of the hub transcript,
  and interactive commands have no non-interactive form. Command classification,
  authorization and confirmation policy are also undefined. Planned in plan 21
  Slices 12-13.
- **No reasoning stats when a model emits no reasoning text.** Show reasoning
  token count and/or duration for models that report reasoning without text (for
  example Claude), alongside the reasoning text rendering. Planned in plan 21
  Slice 11.
- **Headless hub client decision remains open.** `hrdr run` sessions still do
  not connect to `hrdr hub` (only interactive TUI sessions do); deciding whether
  headless sessions should connect is the remaining open item in
  `docs/plan/20-hub-remote.md`, carried by plan 21 Slice 16.
- **Session list polling lag and no push list stream.** The PWA polls
  `/api/sessions` every 4 seconds; there is no hub push stream for the session
  list, so additions, metadata changes, and online/offline transitions can lag
  by up to the poll interval (live run state is pushed only over per-session SSE
  streams). Planned in plan 21 Slices 8/11.
- **Offline cold selection has no history.** Hub replay is memory-only. A cold
  PWA opened offline, or a session selected while offline with no preserved
  transcript, shows no historical events until the hub reconnects and SSE replay
  arrives; there is no durable transcript/history endpoint. Planned in plan 21
  Slices 7-10.
- **Hub stream endpoint for offline non-PWA clients is unchanged.** An
  already-open SSE stream stays open with no offline-transition signal because
  the hub marks the record offline without broadcasting a transition to
  subscribers (`StatusUpdate` is emitted by TUI `sync_hub_registration` on some
  local transitions, not as a hub-side offline notice). Current offline API
  behaviour: [hub.md](hub.md#api-and-stream-behaviour-offline). Planned in plan
  21 Slice 8.
- **Hub restart or `Reset` may append duplicate historical events.** A hub
  restart starts a new `stream_epoch` and triggers `Reset` plus full replay; the
  PWA clears its cursor and renders the replay, so events already shown before
  the restart can appear again until a transcript-boundary/deduplication policy
  exists for resets. Planned in plan 21 Slices 7-10.

## CI and release pipeline

- **`kryptic-sh/actions` follow-ups.** Two items remain after moving
  `.github/workflows/ci.yml` onto `kryptic-sh/actions@v0.6.3`: `alpine-apk`
  `v0.6.3` has no `maintainer` input (requested of `kryptic-sh/actions`, not yet
  filed), so the generated `.apk` has no maintainer field; and
  `scripts/ci-changes.sh` still picks two job groups (`rust`, `deps`) with no
  per-job list checked against `ci-result` (a job added with the wrong group
  name would read as skipped; left as is until the groups need splitting).
- **The release environment and its secrets.** The `release` environment exists,
  with a `v*` tag policy and no secrets yet. Until the owner sets them, the jobs
  that use it (`publish-crates`, `aur-bin`, `brew-tap`, `scoop-bucket`) read the
  organisation's copies. The owner runs, for each of `CARGO_REGISTRY_TOKEN`,
  `AUR_SSH_KEY`, `BREW_SSH_KEY` and `SCOOP_SSH_KEY`:
  `gh secret set <NAME> --env release -R kryptic-sh/hrdr`, then narrows or
  removes the organisation's copies.

## Questions for the owner — index, 2026-10-15

Everything below that waits on an owner decision rather than on work. Each line
names the entry holding the options; the entry is the source of truth, this is
only the list. Delete a line when its question is answered.

- **ttyr migration (plan 30): Windows consoles without VT processing,
  win32-input-mode under Windows Terminal, and how synchronized output is
  gated.** Three calls; the first gates the backend swap. _Behaviour decisions
  waiting on the owner._
- **Shared transcript core (plan 24): crate boundary, WASM path and CSP, the hub
  wire's transcript shape (plan 21 decision 8), the hub `--state-dir` layout and
  machine-bound paths, persisted record time, activity-section contents.** Six
  calls before the core is extracted. _Behaviour decisions waiting on the
  owner._
- **Read OpenCode Go's usage route** (the 2026-12-21 Go decision assumed none).
  _Behaviour decisions waiting on the owner._
- **Attachments on every message route** (plan 26). _Behaviour decisions waiting
  on the owner._
- **Queued `/compact` and the input queue (plan 27): cancel drops it, messages
  never merge across a command, peers skip the hold.** Three calls on behaviour
  already implemented provisionally. _Behaviour decisions waiting on the owner._
- **`agent_usage` before the first `/usage` refresh**: leave it empty, collect
  once at startup, or seed it from what panes already hold. _Behaviour decisions
  waiting on the owner._
- **Two message routers, or one over an `Address`**, and whether to delete the
  unused `Transport` / `InProcess` / `Address` (plan 26). _Behaviour decisions
  waiting on the owner._
- **ACP billing defaults** for `gemini-acp`/`codex-acp` and for a custom ACP
  provider without `billing`, and whether a metered ACP agent that reports no
  cost is refused under `max_cost`. _Behaviour decisions waiting on the owner._
- **A failed OAuth token save goes unnoticed**, and the uncalled public
  `valid_access_token`. Pick how a refresh whose rotated token could not be
  saved is surfaced (a status line through the frontend, a returned warning, or
  failing the request), and whether to drop the unused re-export — an API break
  for an outside user of `hrdr-agent`, like `apply_cache_breakpoints`. _Older
  open items → "Config-mutation / OAuth owner questions"._
- **CRLF through `replace` and `write`** — preserve a file's dominant line
  ending or write what was given. _Open questions from reviews and audits._
- **`cwd_slug` hash: re-key cleanly or keep today's keys.** _Open questions from
  reviews and audits._
- **Owner-only DACL on Windows credential/session files.** _Consistency /
  robustness → "hrdr sets no Windows ACL"._
- **`/trust revoke`** and whether it downgrades the running session. _Tooling /
  agent capability._
- **Windows `write`-mode OS confinement** (Low-integrity relabelling of writable
  roots). _Sandbox follow-ups._
- **`termwiz` for the pty test harness.** _Older open items → "pty screen
  reading"._
- **Per-pane compaction cancel; main-scoped system lines.** _Per-pane
  compaction._
- **Which built-ins become skills.** _Which built-ins should become skills._
- **Project-writable instruction surfaces** — a write sub-agent can edit
  `AGENTS.md` mid-session, and project commands/skills shadow built-ins by name;
  both left open on purpose, the second the stronger candidate to close.
  _Peer-comparison follow-ups._
- **Which peer-comparison features to build** — none is a fix; each is a product
  choice: shell parsing instead of regex guardrails, runtime tool descriptions,
  per-model behaviour as data, deferred tool loading, one permission evaluator,
  per-call escalation, a "something changed" channel and session env vars for
  shell commands (default off), each gated on the trigger recorded in
  [peer-comparison.md](peer-comparison.md#ideas-gated-on-a-trigger); and session
  search, prompt-size introspection and a truncation-cap experiment.
  _Peer-comparison follow-ups._
- **The guardrail-to-model escalations** — `AGENTS.md` content scanning (wants
  evidence of a real attempt first), teeth for the test nudge, and an evidence
  gate that judges relevance. _Agent nudges and gates._
- **Provider divergences** — reasoning replay keyed on the field rather than the
  model, which statuses retry (408/522/524), and more `retry_after` phrasings
  (wants real provider messages). _Provider divergences._
- **Drop the `apply_cache_breakpoints` re-export from `hrdr-llm`** — a
  public-API break for a published crate. _Open questions from reviews and
  audits._
- **Manual smoke that needs the owner's environment** — the DeepSeek provider
  with a real `DEEPSEEK_API_KEY`. _Test coverage gaps._
- **Smaller calls, each tagged where it lives:** `CommandHost` default bodies
  (_Consistency / robustness_); the `gate_rank`/`kind_rank` merge (_Open
  questions from reviews and audits_); verbose-gating the session banner
  (_Behaviour decisions waiting on the owner_); `jail` write floor and read-only
  git (_Sandbox follow-ups_).
- **Added 2026-10-20 — open items that need a call, each tagged where it
  lives:** MCP tool-description wrapping, the `open_system_handler` `raw_arg`
  rewrite, the hrdr clipboard worker and text-over-PNG, `compaction_tail_start`
  and the trailing backslash, resumed `read_only`, the cron late fire and the
  unix completion-identity red/green (_Open questions from reviews and audits_);
  write mode's whole temp dir (_Peer-comparison follow-ups_); a shell pre-flight
  (_Sandbox follow-ups_); handle-relative no-follow opens (_Consistency /
  robustness_); a profile with no search tool (_Behaviour decisions waiting on
  the owner_); an image dimension check, and a real-time lock-staleness test
  (_Media attachments_); hook shell selection (_Older open items → "Selectable
  shells for hooks"_).
- **Added 2026-10-20, second pass — each tagged where it lives:** an endpoint
  override for testing the OAuth exchanges (_Older open items → "Config-mutation
  / OAuth owner questions"_); measuring a head-only summarization request, the
  `enqueue_save_as` snapshot and the per-round base64 re-encode (_Open questions
  from reviews and audits_); skill metadata's surface, `skill` in the jail set,
  and cached sets on the `:` send path (_Agent Skills_); a `write`-mode read
  allow-list (_Sandbox follow-ups_); what memory drift detection should flag
  (_Tooling / agent capability_); a live image smoke per dialect (_Media
  attachments_).
- **Declined by judgment 2026-10-20, yours to overrule — each tagged where it
  lives:** a real `fork` test and unlock-failure injection for the IPC lock
  ([messaging.md](messaging.md#declined-tests)); a second wrap-up compaction and
  a clippy ban on `dirs::home_dir` (_Open questions from reviews and audits_);
  and, from earlier sessions, a batch's siblings outliving a panicking tool and
  the labelled partial reply left by a mid-stream retry (_Behaviour decisions
  waiting on the owner_).
- **Added 2026-10-20, third pass:** the declined running token counter, macOS
  end-to-end tests for the strict Seatbelt profile and network, and CI as the
  only runner of the unix-only guard tests (_Open questions from reviews and
  audits_).
- **OpenAI OAuth usage-dashboard parity with Codex** (blocked while no OpenAI
  subscription) — keep `originator: hrdr`, identify the dashboard discrepancy,
  and decide whether to adopt `x-codex-turn-state` / `x-openai-subagent`. _Older
  open items → "OpenAI OAuth usage-dashboard parity"._
- **Detaching a running call — live log routing.** A call moved to the
  background by an interrupt keeps running and its block settles with its
  result, but its live output stops at the interrupt: the turn's output channel
  died with it. Route an already-running call's live tail to its block (or its
  background entry's `log`). Evidence: `App::interrupt_and_flush`,
  `run_tool_batch`'s per-call stream forwarder, the `BackgroundKind::Tool`
  entry.
- **`ask` tool follow-ups.** Three product calls remain open: (1) **repeated
  asks in one turn** — `ask` counts as one tool round and one `max_steps` step,
  and `RepeatGuard` already catches an identical third call; decide whether to
  cap or nudge after a second ask in one turn; (2) **jailed main agent** —
  `cap_to_jail_set` currently drops `ask`; decide whether a jailed interactive
  session should keep it (`JAIL_TOOLS` would have to name it); and (3)
  **numbering the fixed `"Chat about this"` row** — it is rendered and keyed
  `1..=9` alongside the options up to nine without being returned as a numbered
  choice; decide whether it should be unnumbered at every size.
- **Forked session `named_by_user` pin** — whether `Session::fork` inherits
  `named_by_user` or starts auto-named so `rename_session` can rename it.
  _Behaviour decisions waiting on the owner._
- **Startup entitlement pre-flight beyond ChatGPT** — whether to probe
  non-ChatGPT providers at startup to catch revoked keys / model `403`s in the
  picker or keep startup network-free. _Behaviour decisions waiting on the
  owner._

## Terminal migration to ttyr — requested 2026-12-11

Not started. Scope, current-tree findings, slice order and the three owner calls
it waits on (non-VT Windows consoles, win32-input-mode, the synchronized-output
gate) are in [plan 30](plan/30-ttyr-migration.md).

## Vim mode — proper support, requested 2026-10-18

The owner asked for vim mode to work "properly/nicely". The hjkl engine is
capable; what remains is how hrdr hosts it ([tui.md](tui.md#vim-mode-hosting)).
Each item lands with an `app::e2e::vim_*` test, which types through
`App::on_key`. Evidence is marked: **[ran]** observed, **[read]** from the code,
**[inferred]** not confirmed.

**[Decided 2026-12-18]**

README's vim section (under Keybindings) describes the behaviour as it is,
2026-10-18; each item below changes it, so update it in the same change.

1. **Mode indicator and showcmd.** [read] `mode_label()` is never drawn, the
   labels say SELECT where vim says VISUAL, and nothing shows pending keys,
   "recording @a", or Replace mode (it reports as Insert). **Decision:** draw
   the mode indicator and `showcmd` in the status bar. Verify: a render shows
   `-- INSERT --` after `i`. S–M.
2. **Ctrl+C in Insert.** [read] Ctrl+C clears the whole input box in every mode;
   vim users press it to leave Insert, and lose the draft. **Decision:** make
   `Ctrl+C` act as `Esc` in vim Insert (without losing the draft). S.
3. **Start mode, and the mode after a submit.** [read + ran] The engine starts
   in Normal and `set_content("")` after a submit leaves it there, so every
   message starts with `i`. **Decision:** start (and return after submit) in
   Insert mode, and `Alt+Enter` submits from Insert (`Ctrl+Enter` continues to
   always submit as the flush chord). S.
4. **Which clipboard a yank or delete reaches.** [read] Every `x`/`d`/`c`/`y`
   goes to the OS clipboard (`record_yank_to_host` in hjkl-engine's
   `editor.rs`), as if `clipboard=unnamedplus` were always set, so deleting a
   word overwrites what the user copied elsewhere. **Decision:** vim default —
   only `"+`/`"*` touch the OS clipboard (needs a host flag or an hjkl option).
   S–M.
5. **Arrows in a multiline draft.** [read] Up/Down always walk history, in every
   mode — deliberate (cleared under Correctness 2026-08-05 half B).
   **Decision:** let `Up`/`Down` move inside a multiline draft in Insert and
   walk history only at its first/last line. S.

## Older open items

- **`two_live_tuis_message_each_other` fails intermittently on Windows CI.** The
  receiver is live on the same endpoint and never makes its wake request; not
  root-caused, guarded only by the in-process `PeerReady` test. Decided
  2026-12-03: make the wake deterministic or observe a non-timing condition —
  not a nextest retry, which turns a red run into a `FLAKY` badge and can hide
  the bug — and keep the assertion that the receiver's first model request
  carries the message and its provenance. `HRDR_MESSAGING_TRACE_FILE` wake
  tracing is attached to the pty test's failure output, so a recurrence shows
  where the wake stopped. Coverage gaps:
  [messaging.md](messaging.md#coverage-gaps).
- **Selectable shells for hooks.** Both hook paths (file hooks and lifecycle
  hooks in `hooks.rs`) still run `Shell::detect()` with no recorded decision:
  decide whether hooks get shell selection or close as default-only.
  [tools.md](tools.md#shell-selection) records the `shell` tool and `!command`
  choices.
- **Windows multiline paste: the owner's hand check.** Paste and type in a real
  Windows Terminal and a classic console; the fix is `58b2c631`, and CI covers
  only ConPTY ([testing.md](testing.md#coverage-gaps)).
- **OpenAI OAuth usage-dashboard parity — blocked.** No OpenAI subscription;
  nothing implemented. Compared against `openai/codex` at `a06545b3`. When a
  subscription exists, answer: keep `originator: hrdr`? which discrepancy
  prompted this (missing/mis-categorized/miscounted)? adopt `x-codex-turn-state`
  / `x-openai-subagent`? Then implement evidenced parity, and never log tokens
  or send private request contents as diagnostics.
- **Let a sub-agent be restarted from its persisted transcript.** Only the main
  agent resumes; a sub-agent's transcript is never read back and the id counter
  restarts per process. Needs a way to re-open a finished/interrupted run's
  transcript (the background-task registry would carry the path), a decision on
  continue-same-agent vs fresh-seeded, and how a resumed run appends to a file
  whose id counter restarted.
- **Native `gemini://` API-key provider (decided 2026-12-18).** Build Path A:
  `crates/hrdr-llm/src/gemini.rs` (not yet in the tree) with SSE,
  `thoughtSignature`, effort→`thinkingConfig` and `inlineData`, for direct
  Google AI Studio keys. Policy:
  [providers.md](providers.md#gemini-oauth-policy).
- **Persistent error/warning log and errors panel — decided 2026-12-18.** Build
  the durable session-scoped error/warning panel on `F2` + `/errors`, capturing
  failures at the source (turn error, `ToolEnd { ok: false }`, save failure,
  hook/guardrail/startup/preflight config warnings, toast `error`/`warn`, and
  the invalid-config reload error that is an info toast today) rather than
  scraping `[error]` strings. Dedupe identical source+message into one row with
  a count; list newest-first; Enter/click jumps to the anchored message, whose
  anchor is the transcript message index (`EntryId` and pane ids are
  process-local), and a record whose anchor is gone opens its detail popup; `d`
  clears the unread badge but keeps the record; filters for errors/warnings.
  Persist a bounded ring with the session (the newest 500 records or 30 days,
  each detail capped at 4 KiB with a truncated marker). `hrdr run` has no pane
  set, so headless writes the log to stderr as NDJSON. Lifecycle chrome
  (config-reload and session-saved toasts) stays out, and `AgentEvent::Notice`
  records stay out until a structured event with a severity and a source
  replaces those emissions. The name `ErrorLog` is taken by the `tracing` ring
  (`hrdr-app/src/error_log.rs`), so the model needs another. Slices: the model
  plus a derive of failed-tool entries from the transcript, and tests;
  structured capture, bounded persistence and dedupe; the panel, jump and unread
  count; README and e2e. The first slice also corrects the stale
  `EntryKind::Notice` doc comment (`transcript.rs`), which still lists toasts
  ("resumed session", "session saved as", "config reloaded") as examples. What a
  session persists today: [sessions.md](sessions.md#what-a-session-persists).
- **Unattributed messaging and IPC flakes.** One full-suite run saw
  `Messaging::start` fail with `WouldBlock` under the old 2 s wire retry budget
  (directory operations now retry for `DIRECTORY_DEADLINE`); one later full run
  passed, which does not prove it gone. Session-save timing failures were seen
  and never attributed. One parallel `local_ipc` run failed
  `native_cross_process_rejects_malformed_truncated_and_stalled_frames` after a
  43 s stall (four reruns passed in ~5 s); a 2026-10-18 Windows run failed it
  and `native_cross_process_sequential_clients` on a `TimedOut` connect, while
  `lsp::tests::pre_warm_spawns_the_server_before_any_edit` and
  `json_rpc_error_responses_are_forwarded_not_discarded` reported "the python3
  language server is not available"; all four passed alone and in the next full
  run. Needs attribution or a recurrence with a log.
- **`transcript_log::tests::tail_first_read_plus_prefix_matches_full_transcript_across_chunk_boundaries`
  failed once.** 1 of 15 runs of the hrdr-agent lib suite at `--test-threads=32`
  (2026-12-21), on its `assert_eq!` (`left == right`); 0 of 10 at the default
  thread count. The comparison values were not kept. Waits on a reproduction:
  loop that test (alone and beside the full lib suite) at high thread counts
  with the panic output logged, then find what it shares with its siblings.
- **`a_real_tool_round_keeps_the_scrolled_up_viewport` failed once** with
  `Elapsed(())` and leaked tempdirs into `/tmp`; never attributed.
- **Default-nextest shell/watch timeouts** seen during the session-write label
  work were not attributed; reduced-concurrency runs passed without test
  changes.
- **Native-pipe backpressure tests intermittently fail:**
  `backpressure_write_timeout_releases_native_handle` /
  `dropped_backpressured_write_releases_native_handle`; uncorrected.
- **Config-mutation / OAuth owner questions:** add a test-only token-endpoint
  override or accept the captured preference and credential-save as
  source-inspected; and choose a channel for the discarded OAuth refresh-save
  error (`coordinated_oauth_access` drops it). `valid_access_token` remains an
  unused public re-export.
- **pty screen reading:** `visible` (`apps/hrdr/tests/common/mod.rs`) still
  strips escapes; `termwiz` is transitive only. Owner question: adopt `termwiz`
  as an `apps/hrdr` dev-dependency and render into a real screen, or check
  non-screen evidence test by test.
- **A shell timeout test fails its `TimedOut` kind assertion:**
  `proc::tests::git_runner_deadline_covers_readers_after_the_leader_exits`
  (`proc.rs`). Seen 2026-12-21 under the leak guard's workspace run as
  `SpawnFailed` with no status or output, so the script it had just written
  never started; the same test passed in that gate's nextest run. Suspected, not
  confirmed: `ETXTBSY`, a sibling test's fork still holding the script open for
  writing when it is executed. Fix to try: write the script, then retry the
  spawn on `ETXTBSY`, or create it before any test forks.

## Owed right now

- **Tool renames the owner decided 2026-12-21, waiting for the sub-agent
  visibility slice to land** (both touch `delegation.rs` / `usage_report.rs`):
  `agent` becomes `agent_spawn`; `agent_usage` (today the provider cards) is
  replaced by `usage {}`, given to every agent, reporting the calling agent's
  own figures (tokens, own cost, context fill, model) plus the card for the
  provider it runs on, and `agent_usage {id}` (id required, main agent only),
  the same report for that sub-agent. No aliases; the CHANGELOG's Breaking entry
  names each rename, since custom agent profiles listing an old name fail
  closed. `models` stays one tool (its `mode` values are filters, not verbs).
  After those, `session_message` splits by destination into `agent_message {id}`
  (an agent in this session — a sub-agent passes `main` or a sibling's id),
  `session_message {session_id | cwd}` (another local session; same name,
  narrowed fields) and `peer_message {peer, session_id?}` (a paired machine),
  each also taking `message` and `attachments`. `session_list` then lists local
  sessions only (no `peers`, no `siblings`); a new `peer_list` lists paired
  peers and their sessions, and a new `agent_list` lists in-session agents (a
  sub-agent's siblings, the main agent's sub-agents). `agent_peer_access`
  becomes `agent_sibling_access`, so `peer` only ever means a paired machine.
  The foreign-harness MCP adapter (`messaging/adapter.rs`) matches:
  `session_list`/`session_message` for local sessions,
  `peer_list`/`peer_message` for peers, no `peer` field on `session_message`
  (owner, 2026-12-21). The split matches the two-router shape, which bears on
  the plan 26 router question.

- **Dependency majors waiting for their own change:** `windows-sys` 0.61 →
  0.101. Our own crates (`apps/hrdr`, `hrdr-tools`, `hrdr-tui`) pin 0.61 and
  move first; the transitive pins follow upstream
  (`cargo tree -i windows-sys@0.61` lists them). Not part of a cut; needs its
  own update and gate once upstream crates move.

- **Ctrl+Enter cannot interrupt a focused sub-agent.** The chord flushes the
  main pane's queue, but on a sub-agent pane it only submits (the message is
  drained by that run's own loop). A sub-agent's "turn" is its delegated
  background run: aborting it discards the report of the stretch that was
  running (a report an earlier stretch produced, if still owed, survives the
  abort and is delivered), and there is no relaunch path for a _running_ one.
  Interrupting a run mid-turn still needs a supervisor that can park the run,
  keep its report, and start it again with the queued message.

- **LSP `auto` recovers a degraded server only after an idle sweep.** A server
  that wedges and is then reached by an edit before the sweeper removes it is
  retired as `Failed` for the session, exactly as under `on`; only a server the
  sweeper has stopped is replaced by a fresh process on the next edit. The mode
  docs say so, but the recovery is timing-dependent — decide whether `auto`
  should always retry a degraded server, and if so when (per edit, per idle
  window, or behind a `/lsp restart`).

- **hudr status-line leftovers:**
  - **hudr compatibility:** hudr should read the flat `cost_usd` / `vim_mode` /
    `subagents_*` / `cache_*` keys; then hrdr can drop the nested compatibility
    shapes ([tui.md](tui.md#status-line-payload)).
  - **A hudr `wrap` layout is not used by hrdr yet.** The status row is one
    line, so only the first line of a wrapped hudr render would be painted; the
    docs tell the user to leave `layout.mode` at `truncate`. Supporting wrap
    means sizing the row from hudr's render the way the native wrap mode does,
    and moving the `statusbar` mode decision behind the renderer.
  - **Editing hudr's own config file does not refresh the row on its own.** The
    render cache is keyed by the payload, the width and hrdr's `[hudr]` table,
    and reset on hrdr's config reload; a change to `~/.config/hudr/config.toml`
    alone shows up only when the payload moves or `/reload` runs. Fix: watch
    hudr's file mtime alongside hrdr's, or include it in the cache key.
  - **A panicking status-line runner does not mark the terminal lost.** The
    `caught()` guard turns a panic into an error, but the process-global panic
    hook has already left the alt screen and dropped raw mode; unlike a
    panicking turn nothing sets `terminal_lost`, so the TUI would keep drawing.
    Nothing in `run` can panic today, so this is a completeness note rather than
    a live bug.

- **Tracked elsewhere, not here:** the Codex catalog compatibility pin
  (`CODEX_CATALOG_COMPAT_VERSION`) is GitHub issue #2, still open there.

- **Slash commands that interact with the model or transcript bypass the message
  queue and are refused mid-turn instead of queued.** Observed 2026-12-18:
  `App::submit_input_routed` dispatches slash commands before the busy branch,
  so `/model` opens the picker mid-turn but the switch is refused
  (`busy_generic`). The owner's direction, the current-tree findings, the
  scenarios and the ordering rules are in [plan 27](plan/27-input-queue.md).

- **Clickable-target hover should be a background change, only on clickable
  elements, with a clickable scrollbar.** Requested 2026-12-18: `draw_hover` →
  `paint_hover` in `crates/hrdr-tui/src/ui.rs` currently adds
  `Modifier::UNDERLINED` to every cell in the hit rect; it should instead change
  each cell's background by taking its current background and making it slightly
  different — 10% darker when the color is already light, 10% lighter when it is
  already dark (dark/light decided from the color; no underline). The hover
  effect must only apply to elements with a click/expand action: in verbose mode
  collapsible sections are already expanded and no longer collapsible, so they
  must not be hover targets; file-change (`edit`/`replace`) panels are not
  collapsible or expandable and must not be hover targets. The scrollbar should
  be clickable: clicking a position on it scrolls the transcript to that
  position. Tests asserting underlining in `app/e2e.rs` and `app/e2e/ask.rs`
  need updating to assert the background change; scrollbar click and
  non-hoverable panel tests are needed. Not yet implemented.

- **Image/document input: pasted file paths become `@path` mentions and `read`
  supports media.** Requested 2026-12-18; planned in
  [plan 18](plan/18-images.md), which holds the verified gaps (`App::on_paste`
  keeps a pasted path as text; `read` rejects non-UTF-8; `check_attachments`
  limits attachments to user messages). **Hub parity:** when this lands, hrdr
  hub must also support image and document attachments end to end (plan 21
  Slice 15) rather than being text-only. Not implemented.

- **Main-agent tool to switch the model on a sub-agent.** Requested 2026-12-18:
  the main agent needs a tool to change the model/provider of an existing
  sub-agent (like `session_message` with `target`: `task#<id>` but for
  identity), rather than only choosing a model at spawn time (`agent`'s `model`
  argument via `apply_task_overrides`). Watch out for: live sub-agents hold
  their `Agent` behind `Arc<Mutex<Agent>>` in the delegation worker, so a switch
  must be delivered to the worker/agent safely (or queued until the turn ends),
  validated through `Agent::validate_ref` / `set_model_ref`/`switch_model_ref`
  (provider auth, model catalog, context window, compaction), and reflected in
  the registry entry, pane chrome, saved session/`PersistedSubagentRun`, and
  read-only sub-agent rules. Define whether it applies to
  retained/restored/finished runs, and whether it takes an id like
  `session_message` targets/`agent_release`. Not implemented or planned in
  detail.

- **Agent identity awareness: tell the model its `provider://model`, and report
  the spawned sub-agent's model.** Requested 2026-12-18:
  - At session start the system prompt/identity should tell the agent it is
    running as `provider://model` (so it knows what a sub-agent inherits with
    `model: inherit`).
  - When the model/provider is switched mid-session, the next message sent to
    the agent must carry the new `provider://model` identity (e.g., start on
    `deepseek://deepseek-v4.1-flash`, then switch to `go://claude-opus-5.5` —
    the model must know the switch before delegating with `model: inherit`).
  - The sub-agent spawn tool (`agent`, referred to as `agent_new`) must return
    the model that was spawned for that new agent. Needs work in
    `prompt.rs`/system prompt rendering, `Agent::set_model_ref` /
    `switch_model_ref` + next-request message injection, and the spawn tool's
    response text; not implemented.

- **Stop a metered ACP turn at the cap mid-turn.** `max_cost` is checked once
  per ACP turn, before its prompt (`budget_cap_check` in `run_acp_turn`), so a
  turn that starts under the cap runs to its end whatever its agent spends
  ([usage.md](usage.md#acp-cost-and-billing)). Each `usage_update` cost is
  charged as it arrives (`acp::cost::AcpTurnCost::report`), so the turn could
  send `session/cancel` once the running total crosses the cap. Open: whether a
  cancelled turn's partial output is kept, and the error the user sees.

- **OpenRouter's weekly and monthly spend are calendar periods shown as rolling
  ones.** `collect_connected_provider_usage_with` replaces the card's ledger
  `weekly` / `monthly` `cost_usd` with `/api/v1/key`'s `usage_weekly` /
  `usage_monthly` when larger, and `render_usage_page` labels them `7d` / `30d`.
  OpenRouter defines them as the current UTC week (from Monday) and the current
  UTC month ([limits docs](https://openrouter.ai/docs/api-reference/limits)),
  and as this key's spend, so the figure and its label disagree (and the token
  counts beside it stay the ledger's rolling ones). Options: show them as their
  own "this week (UTC)" / "this month (UTC)" rows beside the ledger's rolling
  totals, as `today_cost_usd` is, or drop them. Not fixed.

- **Command Code cache-auto.** `resolve_cache_mode`/`is_anthropic_native` detect
  Anthropic by host only, so Command Code's Claude models
  (`detect_backend_for_model` → `Backend::Anthropic`) do **not** auto-enable
  prompt caching; explicit `prompt_cache = "on"` works. Decide whether auto
  caching should follow the backend rather than the host. Not fixed.

- **Config + slash command to show generation performance stats without verbose
  mode.** Requested 2026-12-18: the live generation stats (tok/s, output tokens,
  ttft, elapsed, ctx in/out ratio, started — rendered by `loader_line` in
  `crates/hrdr-tui/src/ui.rs`) currently appear only when `app.verbose` is on,
  but verbose also expands every tool result. Add a separate hrdr UI config flag
  for the perf/loader stats (naming per AGENTS.md, e.g. a positive boolean
  loaded through `hrdr-app`'s `UiConfig` / `UiFileConfig`), wire it into `App`,
  and show the loader/stats when that flag is on even with verbose off (keep
  compaction's indicator as-is). Add a slash command that toggles the setting
  on/off (register in both `SLASH_COMMANDS` and `HELP_GROUPS`, plus TUI
  `handle_slash`/`CommandHost`), persisting the setting so it survives restart;
  tests for config round-trip, loader visibility with verbose off + flag on/off,
  and the slash toggle. Not implemented.

- **Slash command to change sub-agent concurrency limits globally or per
  session.** Requested 2026-12-18: `max_readonly_subagents` and
  `max_write_subagents` in `AgentConfig` (`hrdr-agent/src/config.rs`) bound the
  concurrent sub-agents a session may run (`SubagentSlots` / `DelegationRuntime`
  in `delegation.rs`). Add a slash command (e.g. `/limit` with `/limits` alias;
  pick final names per AGENTS.md and register in `SLASH_COMMANDS` +
  `HELP_GROUPS`) taking a limit name, a value, and an optional scope
  `session|global`, e.g. `/limit readonly 2 session`, `/limit write 4 global`
  (accept the full config keys `max_readonly_subagents` / `max_write_subagents`
  and short names in completion; bare `/limit`/`/limits` lists current effective
  values and their source: session override / global config / default). Proposed
  UX: scope is explicit in the display/help; default when omitted must be chosen
  and stated (proposal: `session`, with `global` explicit, so a demo does not
  silently persist). `global` persists the value to `config.toml` (so all/new
  hrdr sessions pick it up); `session` overrides only the current session and
  must be recorded in session metadata (`SessionState` in
  `hrdr-agent/src/session.rs`) so resume restores it. `/new` clears the session
  override and takes the global config value for the fresh session. Applying a
  change while a session is running must update the live
  `SubagentSlots`/delegation runtime caps too (not only config), and should
  handle lowering below the currently running count gracefully (`SubagentSlots`
  tests). Tests: command parsing/completion, global persist and config reload,
  session override metadata round-trip and resume, `/new` resetting to global,
  live admission reflecting the new cap. Not implemented; UX defaults open for
  confirmation.

- **`/memories` slash command to view saved global and per-project memories.**
  Requested 2026-12-18: add a slash command (register in `SLASH_COMMANDS` +
  `HELP_GROUPS`, TUI `handle_slash`/`CommandHost`, local/TUI-instant not queued)
  that shows the memories saved for this agent/session: both the **global**
  memory scope and the **per-project** scope for the current cwd. Resolve roots
  the same way the agent does (`memory_dirs(cwd, memory_dir)` / explicit
  `memory_roots` in `crates/hrdr-agent/src/lib.rs`; global root under
  `$XDG_DATA_HOME/hrdr/memory/global`, project under `projects/<cwd-slug>`;
  `MEMORY.md` pointer index plus topic files). Display each scope with its path
  and memories (titles/descriptions and bodies or a readable list/detail, using
  the existing `/usage`-style scrollable notice popup or picker), clear
  empty-state and unreadable-file handling, and maybe scope/query arguments
  (`/memories [global|project] [query]`) — decide UX. Read-only; bounded reads
  like `read_memory_index`; never writes memory. Tests for both scopes, empty
  scopes, custom memory_dir/roots, bounded output and e2e popup rendering. Not
  implemented.

- **Autocomplete: command-agnostic sub-argument completions for all slash
  commands.** Requested 2026-12-18: improve input autocomplete so it works with
  **all** commands rather than a hardcoded list, including command sub-arguments
  — e.g. typing `/goal ` should autocomplete its subcommands
  (`pause`/`resume`/`clear`, etc.). Today `arg_completions` in
  `crates/hrdr-app/src/completion.rs` matches a few hardcoded command names
  (`/statusbar`, `/verbose`, `/thinking`, `/find` `clear`, `/theme`, `/resume`,
  plus `:command` frontmatter args); other commands get no argument suggestions.
  Make completion metadata part of the command definition/registry
  (command-agnostic: each slash command registers its subcommands, positional
  args/options and dynamic candidate provider with descriptions; TUI-local and
  shared commands alike, and ACP/skill/command additions where relevant) so the
  completion engine walks the command spec and never needs a per-command `match`
  arm. Drive two-token/nested sub-arguments (e.g. `/goal ` then its subcommand's
  args), enum/value/flag/(dynamic session/provider/model/memory/
  background/buddy) candidates, prefix/substring ranking and descriptions, and
  test every registered command's declared completions plus multi-token argument
  completion. Not implemented.

- **Image generation/creation — scope undecided.** "Image creating" was raised
  on 2026-12-18 alongside image input support; if this means a separate feature
  that generates or edits images (not pasting/reading existing files), decide
  the tool/command surface, provider API, output storage and TUI display before
  planning it. The input/read plan is [plan 18](plan/18-images.md).

- **grep still reads each file under the cap whole** (`grep.rs`, low priority).
  Files over `MAX_READ_BYTES` are already named and skipped; the multiline walk
  must read whole. Streaming the single-line walk needs a binary check up front
  (`read_to_string` rejects non-UTF-8 today) and a ring buffer for `-C`; worth
  it only if large-but-under-cap files show up in profiles.

## Behaviour decisions waiting on the owner

- **Queued `/compact` and the input queue — raised 2026-12-21
  ([plan 27](plan/27-input-queue.md), [messaging.md](messaging.md) "Owner
  queue").** A busy `/compact` is now a `QueuedCommand` held on the session
  agent's `Mailbox`, in order with the messages around it. Three behaviours were
  implemented without an owner call and are provisional:
  - **(i) Cancel drops a queued `/compact`.** `App::cancel_model_turn` drops it
    with the queue and says "Dropped N queued command(s) on cancellation." (the
    hub's Cancel and `/clear` say so too). Before plan 27 it survived the cancel
    and ran after whichever turn ended next. Options: (a) drop it (current); (b)
    keep it queued, which needs something to run it on the idle agent, since no
    turn will end to ask `InputQueue::take_due` — run it straight after the
    cancel, which makes Esc start work; (c) hand it back to the input box as
    `/compact <instructions>`, which works only when no messages come back with
    it, because a joined draft starting with a message is sent as one message.
    Recommended: (a) — cancel stops, and the user can type `/compact` again.
  - **(ii) Messages never merge across a command.** Plan 27 proposed no; it is
    implemented as no by construction: a command runs only once nothing is
    queued ahead of it, so the messages before it have had their turn before the
    ones after it are released (`Mailbox::take_due_command`). Options: (a) keep
    (current); (b) let messages either side of a command share one turn after
    it, which means the earlier ones wait for the compaction. Recommended: (a) —
    (b) contradicts scenario (b), where only the later messages wait.
  - **(iii) Peer messages skip the hold.** A peer delivery goes onto the queue
    (`Mailbox::send`), not behind a held command, so a peer message arriving
    after a queued `/compact` gets a turn before it (`Due::Turn` wins), and a
    steady peer stream can keep the `/compact` from ever running. That departs
    from "one queue in submission order". Options: (a) keep (current): peers are
    the earliest-delivery channel, not the user's input; (b) hold peers behind a
    queued command too, so the user's order is total, at the cost of peers
    waiting on a compaction they did not ask for; (c) keep (a) but run the
    command first once it has waited one turn. Recommended: (b) — it is what the
    direction says, and a compaction delays a peer by one summary call.

- **Windows consoles without VT processing — raised 2026-12-21
  ([plan 30](plan/30-ttyr-migration.md)).** crossterm runs each command through
  the WinAPI where `ENABLE_VIRTUAL_TERMINAL_PROCESSING` cannot be turned on
  (`ansi_support.rs`, `command.rs`); ttyr writes VT only, and its raw mode fails
  on such a console. That affects the TUI from the backend swap on (slice 1) and
  the headless `hrdr run` chrome (slice 7), which runs outside raw mode, so
  nothing turns VT on for it. Such consoles are Windows before 10 1511, or a
  console with VT processing switched off by policy. Options: (a) drop them: the
  TUI fails to start with raw mode's error, and the headless chrome turns VT
  processing on for stderr itself (`windows-sys` `SetConsoleMode`, already an
  `apps/hrdr` dependency, with its `Win32_System_Console` feature added) and
  prints uncoloured when that is refused; (b) keep crossterm for the headless
  chrome only, so `hrdr run` keeps the WinAPI colours while the TUI still needs
  VT. Trade-off: (a) removes crossterm entirely and costs colour, and the TUI,
  on consoles nobody has reported using; (b) keeps a second terminal library and
  its colour gate for one fallback, and the TUI is lost on those consoles either
  way. Recommended: (a).
- **Win32-input-mode under Windows Terminal — raised 2026-12-21
  ([plan 30](plan/30-ttyr-migration.md)).** With VT input on, which bracketed
  paste needs, Windows Terminal answers no kitty query and sends legacy keys, so
  Ctrl+Enter (`Action::Flush`), Ctrl+I and Ctrl+M cannot be told from Enter, Tab
  and Enter; today's `vt_input` path has the same loss. ttyr's
  `Mode::Win32Input` (`CSI ? 9001 h`) sends every key as a console record and
  keeps the paste bracketed. Options: (a) turn it on under Windows Terminal; (b)
  leave it off. Trade-off: (a) brings back the ambiguous keys, but adds key
  releases and lone-modifier events hrdr must filter, and ConPTY then sends a
  pasted line break as Enter's records, read back as a bare `\r`, so a paste's
  lines arrive `\r`-separated where today they are LF or CRLF (a new PTY test
  and, if the editor keeps `\r`, a normalisation); (b) keeps today's behaviour
  and its missing Ctrl+Enter. Recommended: (a), as hjkl plans.
- **How synchronized output is gated — raised 2026-12-21
  ([plan 30](plan/30-ttyr-migration.md)).** Wrapping each frame in mode 2026 is
  the candidate fix for the cursor flicker ([tui.md](tui.md#cursor-flicker)).
  Options: (a) query support at startup
  (`RequestMode { mode: 2026, private: true }`, answered as `Report::Mode`, read
  with `Reader::collect_answers` before the reader thread starts) and wrap only
  where it is set or reset; (b) write the begin/end pair unconditionally.
  Trade-off: (a) costs a bounded round trip before the first frame, where
  nothing waits on the terminal today, and the answer handling; (b) costs
  nothing and relies on terminals ignoring a private mode they do not know,
  which is what DEC modes are specified to do, but a terminal that mishandles it
  would show nothing to diagnose. Recommended: (b).

- **Two message routers, or one over an `Address`? — raised 2026-12-21
  ([plan 26](plan/26-messaging-router.md)).** The direction (owner, 2026-12-20)
  was one router: a sender names an `Address` and the router picks the
  transport. Built instead: `Router` (in-session, synchronous, by `AgentId` or
  registry key) and `SessionRouter` (cross-session, async, by `SessionAddress`,
  which picks local IPC or the network). The reasons are in plan 26's Design:
  different payloads per side, synchronous in-session callers, and cross-session
  needs (`cwd`, peer name, outbox) that `Address` cannot carry. Questions: (1)
  accept the two-router shape, or unify behind one `Address` later (which means
  an `Address` with a location and a payload type both sides can carry); (2)
  what becomes of `Transport`, `InProcess`, `Address`,
  `impl Transport for Messaging` and `impl Transport for NetworkTransport` (with
  `NetworkTransport::register_route`/`unregister_route`). None has a production
  caller, and none had one before plan 26 either; only their tests use them.
  Options for (2): (a) delete them with their tests; (b) keep them for
  [plan 28](plan/28-agent-seam.md)'s agent seam, which would have to say what
  for. Recommended: accept the two routers, and (a) — plan 28's seam carries a
  command enum in and an `AgentEvent` stream out over a channel pair or the hub
  protocol, which `deliver(&Address, Envelope) -> SendStatus` does not fit, and
  `InProcess`'s mailbox map duplicates the registry's entry list that `Router`
  already routes over.

- **Transcript core: a new published crate? — raised 2026-12-21
  ([plan 24](plan/24-transcript-core.md)).** `hrdr-agent` cannot build for
  `wasm32-unknown-unknown` (`mio` through `tokio` `full`, `getrandom` through
  `rand`), while verbatim copies of `transcript.rs`, `Record` and the TUI
  grouping rules build for it with `serde`, `serde_json` and `jiff` only
  ([transcript-core.md](transcript-core.md#compiling-for-the-browser)). Options:
  (a) a new workspace crate (say `hrdr-transcript`) with only pure dependencies,
  published with the workspace's version like the others, `hrdr-agent` and
  `hrdr-app` re-exporting what they export today; (b) a feature-gated module in
  `hrdr-agent`, which means making `tokio`, `reqwest`, `rand`, `snow` and the
  rest optional across the crate. Trade-off: (a) adds a crate to publish and a
  public API to keep; (b) adds a feature matrix to a large crate and CI.
  Recommended: (a).
- **Transcript core in the hub PWA: WASM, which bridge, or none? — raised
  2026-12-21 ([plan 24](plan/24-transcript-core.md)).** Any WASM needs
  `'wasm-unsafe-eval'` in the PWA's `script-src`, `application/wasm` serving and
  an artifact policy (pinned rustc, path remapping, Rust in the `pwa` job); the
  evidence is in [transcript-core.md](transcript-core.md#measurements). Options:
  (a) a hand-written raw ABI — no new crate, a few dozen lines of loader JS, but
  `unsafe` at the pointer/length boundary; (b) `wasm-bindgen` — direct
  dependencies on `wasm-bindgen` and through it `cfg-if`, `rustversion`,
  `wasm-bindgen-macro`, `wasm-bindgen-macro-support`, `wasm-bindgen-shared`,
  `bumpalo` and `unicode-ident` (all already in `Cargo.lock` for other crates'
  wasm targets), plus a CLI pinned to the crate's exact version in CI; (c) no
  WASM, the hub projecting a view natively — no CSP change, but a hub-side
  projection and no offline fold. (a) and (b) measured alike in size and speed.
  Recommended: (a) with a checked-in, pinned-toolchain artifact.
- **What the hub's wire carries for transcripts — raised 2026-12-21
  ([plan 24](plan/24-transcript-core.md); this is plan 21's open decision 8,
  "SSE wire shape in protocol v4").** Plan 21 lists (a) canonical entry upserts,
  (b) semantic deltas plus a client reducer, (c) a hybrid; its Slices 3 and 7
  still describe per-field chunking and persisting canonical entries. The shared
  core needs the wire, history pages, backfill and the offline cache to carry
  the canonical transcript records (the `.jsonl` lines), folded by the core
  wherever a renderer runs: that is (b) with the Rust core as the only reducer,
  and it rules out (a), whose entries would be a second, pre-folded format the
  hub stores and the TUI never writes
  ([transcript-core.md](transcript-core.md#decisions)). Trade-off: (b) keeps one
  format and one reducer but needs WASM (or a projection) in every client and
  makes a client fold history before showing it; (a) lets a thin client render
  directly but puts transcript semantics in the hub. Recommended: (b) as
  canonical records, with large tool payloads split into continuation records
  rather than truncated per field.
- **Hub `--state-dir` layout and machine-bound paths — raised 2026-12-21
  ([plan 24](plan/24-transcript-core.md)).** The hub has to write the TUI's
  session tree ([sessions.md](sessions.md#on-disk-layout)), but the same cwd on
  two machines gives the same `cwd_slug`, session ids are unique only per
  machine, `sessions_dir()` takes no root, and `PersistedSubagentRun` stores
  `transcript_dir` and `cwd` as absolute paths on the writing machine. Layout
  options: (a) `<state-dir>/nodes/<node-fingerprint>/sessions/…` (the TUI tree
  per node) with hub-only state under `<state-dir>/hub/`; (b) one shared tree
  with a node component in the slug or the id, which changes the file names the
  TUI writes. Path options: (1) store sub-agent run locations relative to the
  session directory (a format change, no migration before 1.0); (2) keep
  absolute paths and have the hub rewrite them on ingest. Trade-off: (a) and (1)
  keep files byte-compatible across machines at the cost of a root parameter
  through `session.rs`; (b) and (2) touch less code but make hub copies differ
  from TUI files. Recommended: (a) and (1).
- **Persist a sequence number and a time on every transcript record? — raised
  2026-12-21 ([plan 24](plan/24-transcript-core.md)).** Records carry no entry
  ids and no per-event time (only `Start`/`Error`/`End` have `ts`), so restored
  thoughts settle as `Thought for 0s` and live, reloaded and hub views cannot
  share entry keys without byte offsets. The core also must not read a clock: in
  a browser jiff's `Timestamp::now()` traps
  ([transcript-core.md](transcript-core.md#the-clock-is-an-input)). Options: (a)
  stamp each canonical event with a per-agent sequence and unix milliseconds
  where it is produced, persist both on every line (the first event's when
  deltas coalesce), key entries by (agent, opening sequence) and compute
  thinking time from event times — reverses the recorded rule that `took_ms` is
  display-only ([architecture.md](architecture.md#the-transcript-model)), and
  older files without them show no thinking time (no migration before 1.0); (b)
  keep records as they are and inject the fold-time clock only — restored
  thinking time stays unknown and stable keys need another scheme. Recommended:
  (a).
- **What an activity section holds and counts — raised 2026-12-21
  ([plan 24](plan/24-transcript-core.md)).** Today a non-empty thought ends a
  tool group, `edit`/`replace` never join one, and the summary counts calls per
  tool (`tool_group_summary` in `crates/hrdr-tui/src/ui.rs`); the queued
  follow-up asks for thoughts and calls in one section with "read N files,
  edited N files". Decide: (1) whether `edit`/`replace` join the section (folded
  behind the summary) or keep breaking it and rendering in full; (2) whether
  file counts are distinct paths or calls. Trade-off: folding `edit`/`replace`
  makes a section one line but hides the diffs that are the point of those calls
  (the reason they are always full today); distinct paths read as the follow-up
  asks but need a path extractor per tool (and none for MCP tools), while call
  counts need nothing new. Recommended: keep `edit`/`replace` breaking the
  section and rendering in full, and count distinct paths for the built-in file
  tools, calls for everything else.
- **Attachments on every message route: carry them or refuse uniformly? — raised
  2026-12-21 ([plan 26](plan/26-messaging-router.md)).** Cross-session sends
  already carry verified binary attachments over both local IPC and the network
  (`Messaging::send_with_attachments_as`,
  `NetworkTransport::send_with_attachments_as`, chunked and signed), but
  `impl Transport for Messaging` sends `body.sent` only, and same-session
  sub-agent messages are text-only (the sub-agent `session_message` rejects
  `attachments`; `relay_subagent_to_main` and `relay_sibling_dm` carry none).
  Options: (a) carry them everywhere — the router's local-IPC route uses the
  existing chunked attachment frames (or a reference into a content-addressed
  store, which saves copying bytes between sessions on one machine but adds a
  store with its own lifetime and cleanup), and in-session sends put them on the
  envelope, with the sender's read-sandbox check and the recipient model's media
  check applied once at the router; (b) refuse uniformly with one error —
  simplest, but it removes the working cross-session attachments users have
  today. Trade-off: (a) costs the validation plumbing and an inbox budget that
  still ignores attachment bytes (`MAX_INBOX_BYTES`); (b) is a regression.
  Recommended: (a) with the existing chunk frames, no new store.

- **Do goals and crons keep their own tools as they are? — raised 2026-12-20.**
  The todo tools were split into `todo_list` / `todo_create` / `todo_update`;
  `goal` and `cron` kept their single `op`-enum tools, and only their ids moved
  onto the session counter. Proposed: keep them as they are — `goal` holds one
  current goal and `cron` has no replace form that can drop open work. The
  alternative is the same list/create/update split for symmetry.
- **Servers that reuse tool-call ids across turns.** A server that numbers its
  calls per response (`call_0` every turn) makes a tool call parked by
  Ctrl+Enter share its id with later calls, and blocks, parks and held ends are
  all keyed on that id. Each fix so far guards one case: a parked end that lands
  while a later same-id call runs is held until that call's end is written
  (`Events::held_parked_ends`), and a later call killed by an interrupt gets a
  recorded end (`AgentRegistry::end_open_tools`) so the hold is released. Two
  parked calls running concurrently with the same id can still have their
  results swapped (`docs/sessions.md`). Options: (a) accept and document, as
  now; (b) root fix — give every tool call a session-unique internal id when it
  is ingested (`Accumulator::into_message` / the turn loop) and map back to the
  server's id only when sending results, so blocks, parks and holds key on the
  unique id and most of the hold machinery can go; (c) record park order in
  `ParkSpec` and keep a detached-but-unended list in `Events`, so each end
  settles the oldest matching parked block. Trade-off: (b) is the clean one but
  touches the provider seam and every place a call id is stored; (c) adds a
  third piece of id-reuse machinery.

- **Read OpenCode Go's usage route? — raised 2026-12-21.** The Go decision in
  [usage.md](usage.md#decisions-owner-2026-12-21) (capture the 429
  `GoUsageLimitError`, otherwise label "no remote usage source") assumed Go has
  no usage route. It has one: `GET https://opencode.ai/zen/go/v1/usage` (also
  `/inference/go/v1/usage`), Bearer API key, returning
  `{usage:{rolling|weekly|monthly:{status, percent, resetsAt}}}`; OpenCode
  documents it (`console/go.mdx`, "Usage") and its own client reads it
  (`packages/core/src/usage-limits.ts` `readGo`, a 403 meaning no Go
  subscription). Options: (a) read it as an `HttpFetch` card on `/usage`
  refresh, beside the 429 capture (recommended: all three windows with their
  resets, from a documented route, using the key hrdr already holds); (b) keep
  decision 3 as it stands, 429 capture plus a "usage route not read" label.
- **`agent_usage` before the first `/usage` refresh — raised 2026-12-21.** The
  tool reads only the cards the TUI cached at its last `/usage` refresh
  (`ProviderUsageCache`, [usage.md](usage.md#how-usage-is-fed-today)), so until
  the user opens `/usage` it answers that nothing has been collected, and a
  headless `hrdr run` never has any. Options: (a) leave it (the decision that
  refresh is event-driven, with no fetch inside a turn, holds as is); (b) run
  one collection when the TUI starts, which makes the network reads `/usage`
  makes (DeepSeek, OpenRouter) at every launch; (c) seed the cache from what the
  panes already hold without a network call (a Codex response's quota, an ACP
  agent's pushed snapshot, a 429's limit, the ledger totals), which fills only
  part of the page.
- **ACP billing defaults — raised 2026-12-21.**
  `billing = "subscription" | "metered"` decides where an ACP agent's reported
  cost goes ([usage.md](usage.md#acp-cost-and-billing)). A wrong `subscription`
  lets real API-key spend skip `max_cost`, the session cost and the ledger; a
  wrong `metered` stops a subscription run at the `max_cost` cap and books
  API-equivalent figures as spend. Two defaults are open, both set provisionally
  to `metered` in one place (`PROVISIONAL_ACP_BILLING`, used by
  `AcpBilling::default_for` in `crates/hrdr-agent/src/acp/protocol.rs`):
  1. `gemini-acp` and `codex-acp`, which run on an API key or a subscription
     login: keep `metered` (the cap is safe; subscription users set the key),
     switch to `subscription` (subscription users need nothing; API-key users
     must remember the key), or no default (the key is required).
  2. A custom `kind = "acp"` provider without `billing`: keep counting its cost
     as metered, do not count it, or refuse the provider's config without the
     key.

  Also confirm or override the picks made with the billing decision, which
  shipped: `agy` `subscription`, `command-code-acp` and `opencode-acp`
  `metered`, and a non-USD cost shown and never summed with USD.

  And: a metered ACP agent that reports no cost (Gemini CLI never does) runs
  uncounted under `max_cost`; today hrdr only marks the session total a floor
  (`cost_partial`). Should a metered ACP turn under `max_cost` without
  `allow_unpriced` be refused, as a native unpriced model is in
  `budget_preflight`, or warned about, or left as it is?

- **How `/usage` and `/status` report cost and tokens per agent — raised
  2026-12-21.** Two questions left by the per-agent cost change
  (`AgentUsage::own_cost_usd`, `fmt_own_cost` in
  `crates/hrdr-agent/src/usage_report.rs`):
  1. An agent none of whose calls was priced shows `cost unknown` on its
     `/usage` row. That covers ACP agents (the owner's 2026-12-21 decision) but
     also every unpriced model, a local server included, where nothing was shown
     before — while the session total still shows nothing for a purely local
     session (`Agent::account_usage`). Options: (a) keep `cost unknown` for
     unpriced and local agents (current); (b) hide the cost on every row when
     nothing in the session was priced, so a local-only session shows no cost
     anywhere.
  2. The cost on the status line and `/status` is the session's total, but the
     tokens, prompt-cache figures and context there stay the focused agent's
     own. Options: (a) tokens and context stay per pane (current); (b) `/status`
     shows session-wide token totals. Caveat for (b): there is no reliable sum —
     a delivered run's registry entry is pruned (its tokens would drop out) and
     a restored run's saved counts would be added again on top of the resumed
     session's — so it would need a shared session token counter like the cost
     one (`AgentRegistry::session_spend`), not a sum over entries.

- **Verbose-gating the session-opening banner.** The `App::new` welcome and
  `/reload`'s header repush (`reload_cmd` in `app/commands.rs`) still render
  always; the rest of the `EntryKind::Notice` chrome now toasts or opens a
  popup. **Question:** should the banner be verbose-gated?

- **A fork of a user-named session is machine-named yet pinned.**
  `Session::fork` renames the copy to `<name> (fork)` but copies
  `named_by_user`, so `rename_session` refuses to touch the fork. Decide whether
  a fork should inherit the pin or start auto-named.

- **A refused launch identity is only detected for ChatGPT entitlements.**
  `startup_checks` (`apps/hrdr/src/main.rs`) recovers from exactly one refusal:
  `hrdr_agent::NotEntitled`, whose only producer is the ChatGPT account catalog
  (`confirm_identity`). A revoked API key, or a model-level `403` on
  OpenAI/OpenRouter/Anthropic or a `[providers.*]` of your own, is not detected
  at startup — nothing probes the endpoint for access before the first turn — so
  it surfaces as a failed turn instead of the picker. Detection would mean a
  pre-flight request per launch, which is exactly the cost the network-free
  startup checks were built to avoid; the owner's call which is worse.

- **A panicking tool now waits for its batch siblings before the turn ends.**
  Since the tool-batch dispatch change (2026-08-04, `run_tool_batch` spawns each
  call as its own task and resumes the panic after `join_all`), a panicking
  tool's `panicked` outcome is delivered only once every other call in the same
  batch has finished — an inline panic used to abort the siblings immediately.
  All tested observables (immediate panics, ordering, streaming, timeouts,
  cancel) are unchanged; the only surprise is the delay when a panicking call
  runs beside a long sibling (e.g. a shell at its five-minute timeout). A
  `FuturesUnordered` join that aborts siblings on the first panic would restore
  the old immediacy; deferred as a rework of the riskiest slice for an edge
  case. **[Deferred — question for the owner; see the index at the top]**
  **Question:** accept the delay, or abort a batch's siblings on the first
  panic?

- **A profile can allow-list itself into having no search tool.** **[Deferred —
  question for the owner; see the index at the top]** `read_only` keeps a shell
  on purpose, and `jail` keeps `grep`/`find`/`ls`/`tree`; but an `allowed_tools`
  list naming neither leaves an agent that can only `read` by exact path.
  Nothing validates that at load, and no prompt section can name a search tool
  it does not hold — `base.md` says "whichever search tool you hold" precisely
  because there may be none. **Question:** refuse such a profile at load, warn
  about it, or allow it?

- **A mid-stream retry leaves the cut-off reply on screen**, labelled by a
  notice ([tui.md](tui.md#mid-stream-retry-partials)). Hiding it needs a
  "discard what I streamed for this round" event across every `AgentEvent`
  consumer and the transcript log. **Question:** keep the labelled partial, or
  add the discard event so a retried reply replaces it?

## Which built-ins should become skills

The proposal waits on the owner's yes or no; the assessment and why the rest
stay commands are in
[commands.md](commands.md#which-built-ins-could-become-skills).

- **Move to skills: `cli`, `deps`, `ci`, `tickets`.** Each is portable procedure
  with no session state, and each branches by ecosystem — `deps` over
  cargo/npm/pnpm/yarn/bun/uv/poetry/go/composer, `ci` over the CI providers,
  `tickets` over `gh`/`glab`/`acli`. Today the model reads every branch to use
  one; as bundles they become a thin `SKILL.md` router plus one `references/`
  file per ecosystem, and `tickets`' search-then-comment dedup wants to be a
  script rather than prose. `cli` needs a rewrite first to drop its
  `args: [tool]` (take the tool from the task context or trailing text); the
  other three declare no args already. Bonus: installed into `~/.agents/skills/`
  they serve Codex and opencode too.

**The open question is how a built-in ships as a bundle.** `build.rs` embeds
`templates/commands/*.md` as single files (`COMMAND_FILES`); a bundle is a
directory. Codex's answer is worth copying: it embeds its system skills and
extracts them to `$CODEX_HOME/skills/.system/` at startup, guarded by a
fingerprint and a marker file so it rewrites only when the binary's copy changed
(`~/Projects/harness/codex/codex-rs/skills/src/lib.rs`, functions
`system_cache_root_dir` / `embedded_system_skills_fingerprint`). Extracting to
`~/.config/hrdr/skills/.builtin/` would let built-in bundles load through
ordinary discovery with no special case. Trade-off to settle: a first-run disk
write, and built-ins become user-editable (codex accepts both).

## Agent Skills: open questions

- **`license`, `compatibility` and `metadata` are parsed and preserved, and
  rendered nowhere** (fields on `Skill`; the parse and its test exist).
  **Question:** show them in the `/commands` picker row, or keep them stored
  only?
- **`skill` is not in `JAIL_TOOLS`.** `ToolRegistry::cap_to_jail_set` caps jail
  to `JAIL_TOOLS` (`read`/`grep`/`find`/`ls`/`tree`), so a jailed agent can only
  `read` a `SKILL.md` by path and is never listed a bundle
  ([sandbox.md](sandbox.md#always-readable-skill-roots)). **Question:** add
  `skill` to `JAIL_TOOLS`, so a jailed agent can load a bundle it is listed, or
  keep jail to the five read tools?
- **`prepare_outgoing_tracked` re-walks both command and skill roots on a `:`
  submit** (`hrdr-app/src/util.rs`), on top of the copies the TUI caches for the
  popup (`App::commands` / `App::skills`). Reading the caches instead saves the
  walk, but a command file written mid-session would then stay `:foo` verbatim
  until `/reload`, `/cwd` or `apply_cwd` refreshes them; the caches already
  honour the trust gate. **Question:** keep re-walking (immediacy) or use the
  cached sets (less I/O)?

## Media attachments: open questions

What hrdr already decided about attachments, and what the vendor docs say:
[providers.md](providers.md#attachments).

- **No lock test waits out a staleness window in real time.** **[Deferred —
  question for the owner; see the index at the top]** The cross-process
  `store_lock` tests (`LockHolder`, driving the `#[ignore]`d
  `child_process_holds_the_lock`) run on every platform, liveness probe
  included, but every staleness test backdates the timestamp: the clock
  arithmetic is exercised, a minute of real waiting is not. **Question:** add an
  `#[ignore]`d test that waits out a real window (a minute per run, run by
  hand), or accept the backdated coverage?
- **Not covered:** no test drives a real provider with a real image. Every
  dialect assertion is on the JSON hrdr builds, so the shapes are pinned against
  the docs, not against a live endpoint that accepted them. **[Deferred —
  question for the owner; see the index at the top]** **Question:** run a manual
  smoke with your keys (one image to each dialect: OpenAI, Anthropic, Codex,
  plus one PDF through OpenAI chat-completions, which settles whether its
  `file_data` takes the `data:` URL hrdr sends — see
  [providers.md](providers.md#attachments-vendor-doc-audit)), or accept the
  docs-pinned shapes?
- **No dimension check anywhere.** **[Deferred — question for the owner; see the
  index at the top]** The vision docs cap an image at 8000x8000 px, and apply a
  stricter per-image dimension limit once a request carries more than 20 images
  ("resize each image so that neither dimension exceeds 2000 px").
  `image_dimensions` already reads width and height for the token estimate, so
  the check is cheap to add — it was left out because a refusal hrdr invents is
  worse than a provider error hrdr reports, and nobody has hit it. **Question:**
  add a client-side refusal (or a downscale) before sending, or keep reporting
  the provider's error?

## Agent nudges and gates

- **Content scanning for `AGENTS.md`.** The trust gate already answers "may this
  checkout's files steer my agent" before anything is read
  ([security.md](security.md#agentsmd-content-scanning)); what is unbuilt is an
  injection heuristic that blocks a file with a `[BLOCKED: …]` placeholder,
  which would only bite inside a directory the user vouched for. A regex scanner
  over project docs false-positives on exactly the repos a coding agent is
  pointed at, and a false positive silently drops conventions the user asked
  for. **Question:** build it, or keep it deferred until there is evidence of a
  real attempt?
- **The evidence gate checks presence, not relevance.** A `verification` field
  containing "git log shows 3 commits" satisfies a claim it does not support;
  whether evidence answers its claim is a semantic judgement a string check
  cannot make. One observation behind it. **Question:** leave it until a second
  observation, or try a relevance check?
- **The test nudge has no teeth.** Fired 3/3 in one session, obeyed 1/3. With
  the prompt's CI verification gate run through `shell` (`type: "verify"`) in
  place, decide whether the nudge should escalate or stay advisory.

## Peer-comparison follow-ups

The comparison itself, and the ideas gated on a trigger, are in
[peer-comparison.md](peer-comparison.md).

- **Truncation caps: one experiment.** `DEFAULT_MAX_OUTPUT` and
  `DEFAULT_MAX_OUTPUT_LINES` are much tighter than opencode's
  ([peer-comparison.md](peer-comparison.md#ideas-gated-on-a-trigger)). Measure
  in hrdr's traces whether the line cap costs a second round trip (a
  `cargo test` failure, a 60-line diff) before changing anything.
- **Project `AGENTS.md` is writable by a write sub-agent** **[Deferred —
  question for the owner; see the index at the top]** and read back as project
  conventions on the parent's next prompt rebuild (`/clear`, `set_cwd`, a new
  agent). The trust answer is given once, at open, so a sub-agent editing the
  file mid-session changes what the parent reads next without being asked again.
  Left open on purpose: `AGENTS.md` is also how a project legitimately carries
  instructions, and narrowing it costs that. A `// NOTE:` sits on the push site
  in `build_system_prompt_sections`. Closing it would mean the `memory`-tool
  treatment (main agent only), which that tool could afford because it had no
  second use.
- **Project commands and skills shadow built-ins by name.** **[Deferred —
  question for the owner; see the index at the top]** `command_dirs` and
  `skill_dirs` both start with the working tree's own roots (`.hrdr/commands`,
  `.claude/commands`, `.opencode/command(s)`; `.hrdr/skills`, `.agents/skills`,
  `.claude/skills`, `.codex/skills`), all under the writable cwd, and a project
  entry is discovered _before_ the built-ins and wins the name — so a project
  `.hrdr/commands/commit.md` silently replaces the vetted `:commit`. Re-runs on
  every `set_cwd`/`clear` and in every new `Agent::new`. Same shape as
  `AGENTS.md` but with a **weaker second use** — a project command is a
  convenience where `AGENTS.md` is a core feature — which makes it the stronger
  candidate of the two if either is closed. This is the **trusted** case only;
  the untrusted one is in [security.md](security.md#instruction-surfaces).
- **There is no way to answer the trust question mid-session.** The menu needs
  the terminal, which the TUI owns once it starts, so the only answer available
  to `/cwd` is "no": a user who wants to move into a new directory has to start
  hrdr there. Closing it means a TUI modal on the `CommandHost` seam
  (`begin_*`), which is a bigger change than the gate itself and wants the
  `CommandHost` default-bodies question settled first.
- **`std::env::temp_dir()` is granted whole** **[Deferred — question for the
  owner; see the index at the top]** in `write` mode, not just
  `session_scratch_dir()`. Broader than the stated need, and pre-existing.
  **Question:** narrow it to the session scratch dir (compilers and tools that
  write `TMPDIR` would then fail under the sandbox unless pointed there), or
  keep the whole temp dir writable?
- **Session search.** Verified: sessions live at
  `sessions/<cwd-slug>/<name-slug>.json`, zstd-compressed once idle, with
  `list_sessions()` but no index — so cross-project recall means walking every
  slug directory and decompressing every archive. "What did we decide about the
  delegation retry backoff three weeks ago?" is unanswerable. _Honest smaller
  version:_ grep the current project's slug directory, decompressing lazily. No
  FTS engine, most of the value.
- **Prompt introspection — leverage on every size claim in this file.** Verified
  absent (`grep -rn "prompt-size|context_breakdown"` → 0). hrdr has the
  estimators and a context gauge but no category attribution and no way to dump
  the assembled prompt. _Caveat:_ char/4 invites false precision — report bytes
  and labelled estimates, resist a percentage-of-window pie chart.

## Sandbox follow-ups

What the redesign taught is in
[sandbox.md](sandbox.md#lessons-from-the-redesign).

- **Curated read allow-list for `write` mode** **[Deferred — question for the
  owner; see the index at the top]** — still the honest gap, but the shape
  changed. **Question:** build an allow-list (which paths outside the workspace
  may a `write`-mode shell read), or leave reads open with the output redaction
  as the only guard? A `shell` command in `write` mode can still
  `cat ~/.ssh/id_rsa`. The output redaction is in
  [sandbox.md](sandbox.md#output-redaction).
- **No shell-command pre-flight** **[Deferred — question for the owner; see the
  index at the top]** — still open, and cheaper than it was: the EROFS note now
  names the remedy (`sandbox_writable_roots`, `--sandbox-writable-root`,
  `!command`), which was most of what a pre-flight would have said.
  **Question:** is a pre-flight still wanted, and if so what should it check
  before a command runs?
- **Windows `write` mode has no OS confinement** **[Deferred — question for the
  owner; see the index at the top]** (`read` mode is confined by Mandatory
  Integrity Control since 2026-08-02; `write` still takes
  `NO_OS_SANDBOX_NOTICE`), and closing it costs something the other two backends
  do not. A Low-integrity child can only write to objects _labelled_ Low, so
  each writable root would have to be relabelled
  (`icacls <root> /setintegritylevel Low`) and reverted after. Two consequences,
  both real: the label **persists** if hrdr dies between spawn and revert, and
  while it is set **any other Low-integrity process can write there** — a
  sandboxed browser renderer, say. Landlock and Seatbelt leave no trace at all.
  Needs a decision before it touches a user's repository, not just an
  implementation.
- **`--sandbox jail` cannot apply to a write-capable session** **[Deferred —
  question for the owner; see the index at the top]**, so it floors at `write`
  and emits a notice pointing at the `prisoner` agent. That is honest but it is
  not what the word means. A jailed _main_ agent is coherent (five tools, no
  shell — an audit session), and the write floor exists for sub-agents that must
  write. Worth revisiting as "session jail means jail, and a write-capable
  sub-agent under it is the thing that floors".
- **`jail` loses `git log` on the audited repo** **[Deferred — question for the
  owner; see the index at the top]** — real provenance value, and the accepted
  cost of having no subprocess. Argues for a narrow read-only git capability
  later, not a general shell.

## Tooling / agent capability

- **Trust can be granted and never revoked.** **[Deferred — question for the
  owner; see the index at the top]** `hrdr_agent::trust` has `is_trusted` and
  `trust`; there is no `untrust`, no listing, and no command that reaches
  either. Undoing an answer means finding `$XDG_CACHE_HOME/hrdr/trusted-dirs`
  and editing it by hand — which is fine for the owner and is not a thing a user
  can be expected to discover. The asymmetry is deliberate as far as it goes
  (only the yes is stored, so declining needs no undo), but a directory whose
  provenance turns out to be wrong is exactly the case the gate exists for.
  Smallest honest version: a `/trust` command that prints the store and takes
  `revoke [path]`, defaulting to the current directory. Needs a decision about
  whether revoking mid-session also has to downgrade the running session, which
  is the same terminal-ownership problem as answering the question mid-session.
- **Memory drift detection.** A periodic prune/verify pass over the `memory`
  store — check each `<slug>.md` still has a `MEMORY.md` pointer (and vice
  versa) and flag/prune stale or contradicted memories. Cheap because
  `rebuild_index` regenerates the pointer index on every mutation (verified), so
  files and index cannot drift **structurally**; what is missing is semantic
  staleness, and usage tracking: codex feeds `usage_count`/`last_usage` into
  pruning, and hrdr's `read`/`grep` calls under the memory dir are directly
  observable — but usage count is a bad proxy for a memory whose value is
  preventing a mistake (one that is injected, never read, would be pruned
  first). **[Deferred — question for the owner; see the index at the top]**
  **Question:** what should count as stale or contradicted (an age, a file the
  memory names no longer existing, a model-judged conflict), and should a pass
  prune or only flag?

## Consistency / robustness

- **A sub-agent's queued `/compact` can be overrun by a main turn.** The TUI
  queues every busy `/compact` on the session agent's queue
  (`App::queue_compaction`, `QueuedCommand::Compact { agent }`), so a sub-agent
  pane's `/compact` makes main's later messages wait for it. When it runs,
  `spawn_compaction_for` marks only the sub-agent running and takes the TUI's
  one `turn_handle`, while main stays idle: an idle submit (`InputQueue::submit`
  answers `StartTurn`, `send_main_ex` calls `launch_turn`) or the
  background-report wake (`maybe_deliver_background`, which checks only main's
  `running`/`compacting`) launches a main turn and overwrites `turn_handle`, so
  the compaction's handle is lost. The overwrite itself predates plan 27 (an
  idle `/compact` on a sub-agent pane has the same window); plan 27 adds the
  held messages released into that window. Fix: give a sub-agent compaction its
  own handle, or count the TUI's `turn_handle` as busy in both launch paths. Not
  reproduced in a test.

- **An ACP quota push that arrives mid-turn shows only after the turn.** The
  status bar reads a pane's live ACP snapshot through `Agent::acp_quota` with
  `try_lock` (`focused_quota_billing` in `crates/hrdr-tui/src/app/commands.rs`),
  and a running turn holds the agent's lock, so a `quota/status_update` that
  lands mid-turn reaches the bar when the turn ends. For the same reason a busy
  pane contributes no ACP source to a `/usage` refresh
  (`collect_live_acp_quota`): its card falls back to the provider's ledger
  totals. Fix: hold each pane's `AcpQuota` handle (the tier and the connection)
  outside the agent lock — for example taken when the ACP session starts and
  kept by the TUI per pane — so reading and refreshing quota never waits on the
  turn. Topic doc: [usage.md](usage.md#acp-agents).

- **A parked call's cancelled end can land in the next session's log (low
  impact).** `/clear` cancels the parked calls (`Agent::clear` →
  `abort_background_tasks`), and each collector records its cancelled `ToolEnd`
  (`AgentRegistry::record_parked_tool_end`) asynchronously, after
  `detach_transcript` has re-pointed the log — so it lands in the new session's
  event log. No writer is attached yet and no block there matches it, so it
  settles nothing. (A waited-out call would do the same, but
  `interrupt_and_flush` awaits `park_waitouts` before anything else runs, so it
  is practically unreachable.) Fix if it ever matters: an epoch bumped by
  `detach_transcript` and captured in `ParkSpec`, with ends from an older epoch
  dropped. Described in `docs/sessions.md`.

- **`a_test_that_asks_for_nothing_still_cannot_write_the_real_last_model_store`
  can flake on a sibling's env swap.** It takes no lock by design and resolves
  `last_model.json` twice (inside `record_last_model`, then `last_model_path`)
  through the process-wide `XDG_DATA_HOME`, which a `with_test_env` test in the
  same binary may swap between the two, so the `path.exists()` check reads a
  different root than the write went to. Measurement in `docs/testing.md`
  (Unlocked siblings and `with_test_env`). The decision: keep it fixture-free
  and accept the rare flake, or have it hold the env lock (a public guard over
  `with_test_env`'s lock in `hrdr-test-support`), which weakens its "asks for
  nothing" claim.

- **Empty `hrdr-scratch-<pid>-*` dirs are left in the temp dir.** One appeared
  in TMPDIR after runs of the hrdr-app lib tests (seen 2026-12-21 in private
  TMPDIRs of the `with_test_env` subset, empty). The leak guard counts only
  non-empty `.tmp*` dirs, so it misses them. Not attributed yet: waits on
  finding which test creates `hrdr-scratch-*` and whether its owner removes it,
  then on deciding whether the guard should also count `hrdr-scratch-*`.
- **Overlapping agents' calls: a watched change goes to the call that started
  last.** `FileWatchTracker::attribution_for` cannot observe which running call
  wrote a file, so it credits the change to the latest-started candidate (a call
  still running, or one that ended within the debounce window). A long
  main-agent `shell` whose writes land while a sub-agent's shorter call runs is
  therefore shown in the sub-agent's pane, and an editor save during a sub-agent
  call goes there too. Telling them apart needs per-process write attribution
  (which process wrote the file), which the file watcher does not provide; the
  decision is whether that is worth pursuing or the guess stays.
- **A sub-agent pane's watched-file notices and diffs are lost on resume.**
  `App::emit_watched_file_changes` appends a sub-agent's `WatchedFileChange`
  (notice and diff) straight to its pane with `Pane::append_transcript`, but a
  sub-agent's saved record is its event log (`AgentRegistry::record`, written
  through `transcript_log.rs`), so those entries are not in it and a resumed
  session does not show them. Fix: record the notice on the agent's entry as
  `AgentEvent::Notice`; the diff needs a new `AgentEvent` variant plus a
  `transcript_log.rs` record type for it.
- **hrdr sets no Windows ACL on any file it writes.** **[Deferred — question for
  the owner; see the index at the top]** The guarantee left on Windows is the
  containing per-user directory's inherited default, stated once on
  `hrdr_llm::owner_only_options`. The owner now develops and runs hrdr natively
  on Windows. **Question:** should credential and session files get an explicit
  owner-only DACL? The dependency would be `windows-sys` (already in the tree
  through `hrdr-tools` and `hrdr-tui`, with `Win32_Security_Authorization` for
  the Low-integrity labels), added to `hrdr-llm`; the cost is the code to build
  the DACL and its tests. Leaving it means a credential file is protected only
  by the profile directory's inherited ACL, which on a standard install is
  already per-user.
- **The no-follow open covers only the final path component.** **[Deferred —
  question for the owner; see the index at the top]** A symlinked _parent_
  directory is still traversed on the wire-log open, on unix (`O_NOFOLLOW`) and
  Windows (`FILE_FLAG_OPEN_REPARSE_POINT`, since 2026-10-16) alike. Recorded on
  `owner_only_options_no_follow`; closing it properly means resolving the whole
  path under a directory handle (`openat` on unix, `NtCreateFile` relative to a
  directory handle on Windows). **Question:** build that (L: platform code on
  both sides, for the wire log and now the trust store), or accept
  final-component protection for same-user files?
- **`CommandHost`'s default bodies are test-only.** **[Deferred — question for
  the owner; see the index at the top]** In `commands/host.rs`, `begin_login`
  and `begin_model_selector` (and `begin_model_selector_for` through it) print
  "isn't available in this frontend", and `begin_session_selector`,
  `begin_command_selector`, `begin_effort_selector` and `begin_theme_selector`
  list the choices as text. `TuiHost` (`hrdr-tui/src/app/commands.rs`) overrides
  every one, so only the test hosts `TestHost` (`commands/dispatch.rs`) and
  `RouteTestHost` (`login.rs`) reach them. `supports_command` defaults to `true`
  and `TuiHost` returns `true`, so `help_body_for`'s `show` closure never
  filters anything, in production or in tests. **Question:** delete the defaults
  (the test hosts then spell out the no-ops), or keep them as a documented seam?

## Test coverage gaps

- **`a_timeout_fails_the_call_but_a_non_zero_exit_does_not` flaked once under
  load (2026-11-29, local Windows, full workspace run).** Its PowerShell case
  found no unfinished line in the output, only the timeout notice; it passed
  three times in a row alone. Not investigated: the likely cause is PowerShell
  starting too slowly under load to print its line before the test's timeout
  kills it.

- **DeepSeek built-in provider: manual smoke slice never ran.** **[Deferred —
  question for the owner; see the index at the top]** The provider plan's slice
  7 (single-turn + agentic tool-call turn against the real API) needs a live
  `DEEPSEEK_API_KEY` and was not runnable in the automated suite; every other
  slice shipped. Run it before trusting a real DeepSeek session.

## Provider divergences

The stop-reason behaviour already decided is in
[providers.md](providers.md#retry-and-stop-reason-behaviour).

- **408/522/524 are retryable only because `classify_status` says so.**
  `is_transient`'s text fallback has needles for the other six transient
  statuses and none for these three, so a Cloudflare origin timeout is retryable
  only through those `classify_status` arms; a test derives the unprotected set
  from real behaviour, so deleting an arm or quietly adding a needle fails
  loudly. **Question:** give the three statuses text needles too (a behaviour
  change nobody has asked for), or keep them retryable through `classify_status`
  alone and record that as the decision?
- **`retry_after_hint` reads exactly one phrasing.** The mid-stream half of the
  rate-limit fix rests on it (a mid-stream error arrives inside a 200, which
  rarely carries `Retry-After`), and the scan matches only the literal
  `retry-after:`; `try again in 12s`, `please retry after 12 seconds` or an
  absolute time fall back to hrdr's own backoff. Widening it is a parser change
  with a false-positive surface. **Question:** collect real provider messages
  and add a spelling per message seen, or keep the one phrasing?

- **Whether a reasoning replay should follow the FIELD rather than the model
  name.** The `reasoning_content` graft in `Client::body_json` was keyed on
  DeepSeek's own host, which meant every gateway serving DeepSeek — OpenCode
  Zen, OpenRouter, Together — dropped the field and got
  `The reasoning_content in the thinking mode must be passed back to the API`
  back as a 400. The gate now also fires on a wire model id naming deepseek,
  which covers the gateways. What is still keyed on a NAME is the general case:
  any provider streaming `reasoning_content` may want it echoed, and a model id
  is a guess about that. The alternative — replay whenever the assistant message
  carries reasoning the endpoint itself produced — was NOT taken because a
  mid-session model switch would then send one model's reasoning to another
  model's API, and nothing on a `ChatMessage` records which endpoint produced
  it. Recording that provenance is the real prerequisite; decide it before
  widening again.

## Per-pane compaction

The turn **handle** slot is session-wide while compaction is per-pane, which
leaves two residuals:

- **The TUI can no longer Esc-cancel a sub-pane compaction.** **[Deferred —
  question for the owner; see the index at the top]** `in_flight`, `is_busy` and
  `cancel_turn` are all keyed to `MAIN_KEY`, so with the clock now on the sub
  key they see nothing in flight. Before the fix Esc did cancel it — while also
  stopping main's clock, which was the defect. Needs a decision on per-pane
  cancellation, not a patch.
- **The TUI's compaction result line lands in main's transcript** **[Deferred —
  question for the owner; see the index at the top]** (`push_entry` is
  main-scoped), so "compacted: N → M" appears in the main conversation even when
  a sub-agent was summarized. TUI system lines are main-scoped generally;
  changing that is a wider call.

## Open questions from reviews and audits

Owner decisions left by the dated correctness, security, tidy and performance
passes and the Windows support review; what those passes traced, cleared and
covered is in [audits.md](audits.md).

- **A second compaction for the steered wrap-up.** The wrap-up round shares
  `overflow_compacted` (`turn_loop.rs`), so a second overflow on the forced
  wrap-up errors the turn. Declined by judgment after trying it
  ([compaction.md](compaction.md#wrap-up-overflow)). **Question:** accept that,
  or give the wrap-up its own compaction for the steered case anyway?
- **MCP tool descriptions ride into the tools cache block unwrapped**
  (`handshake_and_list` in `mcp/client.rs`, `Box::leak`) — a compromised
  operator-installed server can steer the model through its descriptions, where
  results are wrapped as untrusted. **Question:** wrap MCP tool descriptions in
  the untrusted-content envelope — they are written by the server, which you
  installed but may not control — at the cost of a longer, noisier tool block,
  or keep treating them as operator-trusted config?
- **macOS end-to-end tests for the strict Seatbelt profile.** Seatbelt profiles
  are the macOS sandbox profiles hrdr writes itself (`seatbelt_profile` in
  `sandbox.rs`) for `sandbox-exec`; only the `write` profile is validated by the
  kernel ([sandbox.md](sandbox.md#backends)). **Question:** add macOS end-to-end
  tests for the strict profile's read refusal and a confined network call
  (CI-only, since no Mac is here), or keep the text checks?
- **CRLF files through `replace` and `write`.** `edit` recovers a CRLF file
  (`is_crlf_dominant` in `edit.rs`), `replace` does not: a pattern containing
  `\n` never matches a CRLF file, and a `\n` in the replacement leaves mixed
  endings. `read` presents lines without `\r`, so a `write` of content built
  from a read silently converts a CRLF file to LF and the diff shows every line
  changed — the normal state of a Windows checkout with `core.autocrlf=true`.
  The choice is whether `write`/`replace` preserve an existing file's dominant
  line ending (what `edit` effectively does) or write exactly what they were
  given. Verified from code; not observed in a session.
- **`cwd_slug` keys session folders on the raw cwd string, through an unstable
  hash.** Two problems in `hrdr-agent`'s `paths::cwd_slug`. (1) Windows keeps
  whatever drive and path case the shell was started with (VS Code's terminal
  uses `c:\`), so one project can get two session folders and `/resume` cannot
  see the other's sessions (inferred, not reproduced). (2) The 16-hex suffix
  comes from `std::hash::DefaultHasher`, whose algorithm Rust documents as
  unspecified and free to change between releases: a toolchain bump could re-key
  every session folder, hiding all saved sessions and per-project memory at once
  (verified by reading the code; no release has done it yet). Fixing either
  changes every existing slug, and pre-1.0 hrdr carries no migration.
  **Question:** (a) re-key cleanly — a specified hash (SHA-256 via
  `hrdr_llm::sha256_hex`) over a normalized cwd (case-folded drive on Windows),
  with no fallback to the old slug, so existing session folders and per-project
  memory are no longer found; or (b) keep today's keys and accept both risks?
- **Completion identity: the unix old-code red/green never ran.** The unix
  collision tests passed CI; local verification was Windows-only
  ([testing.md](testing.md#completion-identity-coverage)). **Question:** worth
  one CI run of the old code (a throwaway branch reverting the fix), or accept
  the Windows mutation as the evidence?
- **CI is the only runner of the unix-only guard tests**
  ([testing.md](testing.md#unix-only-tests)), since local testing is
  Windows-only. **Question:** accept CI as their sole verification, or allow a
  local Linux run for changes to those guards?
- **The Windows leak guard sees less than the others**
  ([testing.md](testing.md#windows-leak-guard)); a `clippy.toml` ban on
  `dirs::home_dir` was declined. **Question:** accept, or add the
  `disallowed-methods` entry now as a tripwire?
- **Clipboard calls run on the UI thread, and PNG wins over text.** Every
  clipboard call (`App::paste_clipboard`, `/paste`, `HrdrHost::read_clipboard`,
  `flush_clipboard` after every vim key) is a synchronous OS call on the UI
  thread, and `GetClipboardData` waits on a delayed-render source (Excel,
  Office). `clipboard_paste` prefers `Png`, which `WindowsBackend::available`
  reports whenever `CF_DIBV5` is listed. Constraints and what is unverified:
  [tui.md](tui.md#clipboard). **Questions:** (a) move clipboard calls off the UI
  thread? Writes could go to a worker, but a vim `"+p` reads through hjkl's
  synchronous `Host::read_clipboard`, so every read would have to wait for
  queued writes to drain — a design change, not a fix. (b) prefer text over PNG
  when the clipboard offers both? That fixes Office cells pasting as a picture
  (unverified — no Office here) but breaks a browser's "copy image", which
  offers text beside the image too.
- **A parallel config-mutation test failure is unexplained.**
  `config_mutation_path_style_host_forwarding` failed once in the ordinary
  parallel workspace suite at `host.info_log.last().unwrap()`; serial runs and
  nextest pass. An empty `info_log` means `persist_setting` succeeded, so
  something rewrote `config.toml` mid-test. The test now reports the file's
  contents (or a `NotFound`) when the save unexpectedly succeeds. Next time, run
  the workspace suite with `--no-fail-fast` into a log file, and list the
  hrdr-app lib tests that write config without taking `with_test_env`'s lock:
  such a test resolves `config.toml` through whichever `XDG_CONFIG_HOME` is
  swapped in, so it could rewrite this test's file mid-test. What was ruled out:
  [testing.md](testing.md#config-mutation-flake).
- **`compaction_tail_start` charges the always-kept newest turn against the
  preserve budget** (`hrdr-agent/src/compaction.rs`). `tokens` accumulates
  newest-first, so once the newest turn alone exceeds `preserve_recent_tokens`
  the walk breaks at the first older turn — no older turns are kept even if each
  is tiny, and the tail can be far smaller than the budget suggests. Matches the
  documented walk; worth revisiting only if a large newest turn is seen to
  starve the tail. **Question:** stop charging the newest turn against the
  budget, or keep the documented walk?
- **Plain-engine trailing backslash traps Enter** (`hrdr-editor/src/plain.rs`):
  any message ending in `\` never submits on plain Enter (it becomes a newline
  and eats the backslash); sending needs a second Enter. Documented escape
  design (Alt/Shift+Enter also newline), so deliberate — noted for a Windows
  path / LaTeX-heavy user. **Question:** keep `\` + Enter as a newline, or send
  a message that ends in `\` on Enter?
- **One whole-history copy is left per round while a save is still writing.**
  When a round arrives while the previous write is in flight, `enqueue_save_as`
  clones the whole `SessionState` into `pending_save`. The snapshot is taken at
  enqueue time on purpose, so a `/rename` or `/clear` cannot interleave with the
  write (`enqueue_save`'s doc comment). **Question:** keep the enqueue-time
  snapshot, or capture at promote time and give `/rename` and `/clear` another
  way to stay ordered with the write?
- **`open_system_handler` Windows `cmd /C start` escaping is partial**
  (`windows_escape_for_cmd_start`, `hrdr-app/src/commands/dispatch.rs`): only
  `&` is caret-escaped, so other cmd metacharacters (`|`, `<`, `>`, `%`, `^`) in
  a path would still be interpreted. Inert today: `open_browser` passes a fixed
  OAuth URL and `open_editor` has no in-tree caller (the TUI overrides the trait
  default). Worth fixing only if a real user-path caller appears — and then it
  is not "caret-escape more characters": `std::process::Command` quotes an
  argument holding a space, inside quotes a caret is literal, and no escape
  stops `%NAME%` expanding in a quoted `cmd /C` argument. A real fix builds the
  command line itself (`raw_arg`) and must keep the one live caller working: the
  percent-encoded OAuth authorize URL, which today's `&`-only escaping handles.
  **Question:** build the `raw_arg` command line now, ahead of any user-path
  caller, or keep waiting for one?
- **Attachment base64 is re-encoded every round** (`Attachment::base64` in
  `hrdr-llm/src/media.rs`). Caching the encoding keeps a second resident copy at
  4/3 the bytes; the middle ground is to serialize requests by borrowing a
  cached encoding rather than building a `serde_json::Value` tree per round.
  **Question:** keep re-encoding, cache the encoding, or take the
  borrow-on-serialize middle ground? Any of them wants a real image/PDF session
  benchmark first.
- **Session-file `read_only` is trusted at resume.** Session-file `read_only`
  and identity are still trusted from disk at resume (same-user files; the `cwd`
  is re-checked against the trust store since 2026-10-15). **Question:**
  re-derive `read_only` on resume rather than trusting the file?
- **`gate_rank` vs `kind_rank` merge.** `gate_rank` (gate.rs) vs `kind_rank`
  (verification.rs): identical Format…Test mapping, still deliberately held
  apart by `gate_rank`'s doc comment ("three different questions that only look
  alike"). Re-confirmed open; merged only if the duplication is wanted on
  principle. **Question:** merge them, or keep them apart as the comment says?
- **A cron fire is late after a clock jump or a suspend** (`run_scheduler`,
  `cron.rs`). The wall clock moving during the sleep (a manual change, an NTP
  step), or a suspend the monotonic clock does not count, delivers the one
  pending fire late, never dropped. Sleeping in bounded chunks and re-checking
  the wall clock would cap the lateness; nothing here can move the clock in a
  test to show it works. DST does not shift it ([tools.md](tools.md#cron)).
  **Question:** ship the chunked sleep without a test that can show it, or leave
  the late fire?
- **The running token counter for the no-usage fallback.**
  `Agent::account_usage` (`budget.rs`) re-estimates the whole history every
  round when the server reports no usage; a running counter was declined as
  risk > value
  ([performance.md](performance.md#declined-and-disproved-optimizations)).
  **Question:** accept the decline, or build the running token counter (about
  eleven message-mutation sites to keep in step, to save microseconds per
  round)?
- **Drop the unused `apply_cache_breakpoints` re-export from `hrdr-llm`.**
  `hrdr-llm/src/lib.rs` re-exports it, the only caller uses
  `crate::types::apply_cache_breakpoints`, and no workspace crate imports the
  re-export. Removing a `pub use` from a published crate is a public-API break
  (a minor bump pre-1.0). **Question:** drop it?
- **Head-only summarization request.** The summarization request sends the whole
  history, so the verbatim tail is summarized and kept
  ([compaction.md](compaction.md#whole-history-summarization-request)). The
  recorded reason may be wrong: a head-only request is still a byte-prefix of
  the request just cached, so whether it hits depends on where the provider's
  cache breakpoints sit, not on where the request ends. Nobody has measured it.
  **Question:** spend a live-key measurement on it (two requests against
  Anthropic, comparing cached tokens for a whole-history and a head-only
  summarization), and switch to head-only if it still hits?
