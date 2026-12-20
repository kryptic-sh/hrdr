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
- **Add a small-slices / small-commits rule to the hrdr system prompt.**
  `crates/hrdr-agent/src/templates/base.md` has no guidance on keeping work
  increments narrow; add a Slicing section so hrdr sessions split broad plans
  into small, coherent slices and commits limited in scope and easy to review,
  and land each verified slice promptly instead of accumulating a large
  uncommitted diff. Add or update prompt tests as needed.
- **Remove the steer variant from queued-message handling.** The mailbox queue
  already delivers an envelope as a steer when the turn allows it (drained
  before the next model request) and starts a turn when idle, so the separate
  steer branch is leftover from an older implementation. Every queued message
  already goes in at the earliest point one can: `drain_steering` runs at the
  top of each round in `Agent::run` (`turn_loop.rs`), so it reaches the model as
  soon as the current response and its tool round finish (a streamed response
  cannot take input mid-stream), and a message queued while idle, or after a
  response that ends the turn, starts the next turn. "Steer" therefore names no
  behaviour a plain queued message lacks (owner, 2026-12-20). Collapse
  `HubCommand::Steer`, the hub prompt route's `steer` flag, the PWA "Steer
  active turn" checkbox, `hub_steer`, and any prompt/steer split in the TUI
  queue path into one prompt route with clear idle-vs-running semantics, and
  update protocol, PWA, TUI, tests, and changelog. Ordered by the owner to
  follow the next BCTP release; that release is on hold (2026-12-20), so this no
  longer waits for it.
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
  Slices 7/8/9), and deferred sub-agent prompt/steer/cancel control (currently
  view-only). The minimal child wire is v4 ahead of the full Slice 3
  transcript-entry wire, which must extend v4 or bump the protocol again.
- **Session cost is not in durable transcript metadata.** `AgentUsage.cost_usd`
  and `SessionUsage` are held in the session snapshot/statusline, but the
  durable transcript (`transcript_log::Record` and the session `.jsonl`) has no
  cost metadata, and hub history cannot show what a session cost after a hub
  restart. Persist the session cost total (including `cost_partial`/floor
  semantics) in transcript metadata and surface it when a restarted session or
  hub history is loaded.
- **Sub-agent cost is not aggregated into main session costing.** `AgentUsage`
  is per agent (`crates/hrdr-agent/src/usage.rs`), so delegated sub-agents on
  other models or providers are missing from the main session cost total shown
  by the statusline/session/hub. Roll sub-agent usage and cost into the main
  session costing with unpriced/partial handling, for live, persisted, resumed,
  and hub views.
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
  advertised. Do not auto-forward hrdr's stored `xai` key into the child env
  without a decision. Deferred/follow-ups: upstream marks Chat Completions
  deprecated in favour of `/v1/responses`, while hrdr's Responses backend is
  currently ChatGPT/Codex-gated — track an xAI Responses migration; note Grok
  ACP's `_meta.grokShell.availableCommands` and unverified live-binary
  capabilities/platform behavior (Windows via PowerShell/WSL). Open decisions
  for the owner: canonical provider name `xai` with `grok` alias vs canonical
  `grok`; `api.grok.com` vs `api.x.ai`; stay API-key + ACP vs mirror CLI client
  id; ACP credential plumbing (env/`grok login` vs forwarding saved key); enable
  `prompt_cache_key` for xAI; accept Chat Completions deprecation vs implement
  Responses now; no hardcoded model vs fallback model. Owner decision
  (2026-12-20): implement Grok like Antigravity/Claude — API-key provider for
  full API usage and the `grok-acp` preset for subscription usage.
  Implementation is queued; remaining choices above (canonical name, endpoint,
  credential plumbing, `prompt_cache_key`, Chat Completions vs Responses,
  fallback model) still need to be settled as part of that slice.
- **Context-window/auto-compaction mismatch on a 1M model (2026-12-20).**
  Session `session-36` ran `go://deepseek-v4.1-flash` (1M catalog/saved window),
  yet all 10 `ContextFilling` notices in `session-36.jsonl` fired at
  184.6k–191.4k prompt tokens — the 200k threshold
  (`200_000 - 16_384 = 183_616`) belonging to the launch model
  `zen://deepseek-v4-flash-free`. Investigation found a startup race:
  `spawn_auto_resume` starts before `spawn_context_probe` (run_loop); the probe
  spawns because the initial pane window is `None`, then its
  `TurnMsg::ContextWindow` unconditionally sets the pane and the agent's window
  after auto-resume restored the session provider and its 1M window.
  `set_context_window` also latches `context_window_probed`, so
  `ensure_context_window` never corrects it. Related gaps:
  `adopt_state_inner`/`restore_session_provider`/`apply_reference` trust a saved
  window over a freshly derived one, `ResolvedModel::context_window` is never
  refreshed when the catalog changes, and `session.base_url` stayed at the
  launch endpoint after resume. Fix the probe to wait for auto-resume and carry
  identity/generation, re-derive the restored model's window before using the
  saved one as fallback, and add regression coverage for the startup auto-resume
  probe race and model-catalog refresh. Startup ordering invariant (owner
  2026-12-20): do not construct the fresh Agent/main-pane session state or start
  startup probes/hooks until the auto-resume decision says there is no session
  to resume; currently `App::new_with_options` builds the fresh launch-config
  agent and pane first, and `run_loop` starts health/context/hooks while
  `auto_resume_in_flight`. Hub connect deferral (`2f0d3dd`, on `main` but not in
  installed `0.32.0`) already prevents the provisional session registration, but
  the fresh in-memory session/probes still start before resume settles. Reported
  by owner 2026-12-20; queued next after hub Markdown Slice 2. Still live at the
  end of `session-36`: 20 compactions, every full-stage one at a
  184.6k–192.7k-token summary prompt on a 1M window; it was then displaced by
  Slice 6a-1 when the todo list was lost (entry below).
- **The todo list is lost when the model replaces it after a compaction
  (2026-12-20).** In `session-36` the stored list survived every compaction
  (`session-36.json` `todos` is intact), but the model's _view_ of it did not:
  the compaction at `session-36.jsonl` line 48703 (elided-history stage) was
  followed at line 48871 by a `todo` call rebuilt from the summary, which
  dropped every open item the list held before it — Slice 6a-2 TUI child
  forwarding, Slice 6a-3 PWA child views, and the follow-ups queued for the next
  cut (context-window/startup-ordering fix, BCTP release, steer-variant removal,
  `paru` update of the local install). Later the owner asked for "the fixes
  planned for the next cut" and the model could not find them; it eventually
  recovered them by grepping its own transcript. Mechanism: `TodoTool` is
  replace-only ("The full task list, replacing whatever was there before") and
  has no read form, and neither `continuation_framing` nor `Agent::compact` puts
  the live `todos()` (or `active_goals()`) into the post-compaction context, so
  the model only has whatever the summary happened to carry. The turn-end
  nudge's "do not replace, collapse, or drop items" text never fires here: it
  only lists items still in the list, and replaced items are gone. Owner
  decision (2026-12-20): make a wipe impossible by the tools' shape. Replace
  `todo` (pre-1.0, no compatibility with the replace form) with three tools:
  - `todo_list` — no arguments; returns the current list (`#id`, status,
    content, `waits_on`). Read-only.
  - `todo_create` — `items: [{content, status?, waits_on?}]`, always a list (one
    todo is a one-item list); appends, returns the new ids and the full current
    list; cannot touch existing items.
  - `todo_update` — `updates: [{id, status?, content?, evidence?, waits_on?}]`,
    always a list (one change is a one-item list); changes only the items it
    names and leaves the rest as they were; applied as a whole or not at all;
    refuses an unknown id, a `completed` without `evidence`, a second
    `in_progress` item and a waiting loop between todos; returns the full
    current list.

  There is no delete and no replace: an item leaves by being marked `cancelled`
  or `completed`. **One id space per session (owner, 2026-12-20): every id the
  model or the user refers to comes from one session-scoped counter**, so
  `waits_on` and every other id argument take any id without ambiguity, and
  `waits_on_todo` goes. Today there are six counters: `BG_SEQ`
  (`BackgroundTask::next_id`, `crates/hrdr-tools/src/lib.rs`: background shells,
  sub-agent `task#N`, detached tool calls, cron deliveries; process-global,
  restarts at 1 each launch), `LIVE_SEQ` (`registry.rs`: the agent key panes and
  frontends use, separate from `task#N`; process-global), `SUBAGENT_SEQ`
  (`delegation.rs`: the `NNN-slug` sub-agent transcript file number;
  process-global), and per-list highest-plus-one minting for todos
  (`assign_ids`, `todo.rs`), goals and crons (`next_id`, `goal.rs` / `cron.rs`),
  which are persisted. Fold them into one counter persisted in session state and
  seeded above every persisted id on resume, so an agent's `task#N`, pane key
  and transcript number are one id and no todo, goal, cron, command or agent
  ever shares an id with another. Every id argument accepts `N`, `"N"`, `"#N"`
  and `"task#N"` through one shared parser (see "Id arguments given as strings
  are refused" below). Out of scope: identities nothing outside the code refers
  to (transcript `EntryId`, deliberately not persisted; render-cache ids;
  temp/spool sequences; nonces). Check while there which id the hub
  child-session wire (plan 21 Slice 6a-1) keys children by, since it moves with
  this; and see "Sub-agent run records get a wrong or missing `finished_at`"
  below for the resume collision this also closes. Also: the compaction
  continuation message carries the current todos and goals (a model cannot ask
  for a list it does not know exists); the turn-end nudge text in `turn_loop.rs`
  ("send the full list back") is rewritten around `todo_update`; `TodoUpdated`
  events and the TUI/hub todo views keep receiving the whole list. Regression
  tests: a `todo_update` leaves every item it does not name as it was; a resumed
  session mints ids above every persisted id of every kind, and no two kinds
  ever share an id; compacting with open todos carries them into the
  continuation message.

- **The turn-end goal nudge ignores running background shell tasks
  (2026-12-20).** In the same session the full gate ran as background task #36
  under `gatr job`, queued for hours behind another session's perf lock. The
  todo nudge respects `waits_on`, but the goal nudge in `turn_loop.rs` is
  skipped only by `has_running_subagent()`, so each turn that ended while #36
  was queued drew a "turn ended with 1 pending goals" nudge (9 in the session)
  and a filler "still blocked on #36" reply. Suppress the goal nudge while a
  background task is running, or while an active todo `waits_on` a running task,
  the same way the todo nudge treats waiting items. Needs a test that pins it.
- **Models keep sending `timeout_secs` below the default (2026-12-20).**
  `session-36.jsonl` has 138 `timeout_floor_note` notes ("timeout_secs=N was
  raised to the 300s default") and 9 calls that used the made-up key
  `timeout_seconds`, which is silently ignored. The note is meant to stop the
  next call from repeating the value; with deepseek-v4.1-flash it did not (calls
  kept passing `timeout_secs: 60`/`120`, and even `300` on `todo` and `read`).
  Options: reject unknown argument keys such as `timeout_seconds` with an error
  that names the real key (see the poison-removed-params rule), and word the
  `timed_parameters` description so it says outright that only values above the
  default have any effect. Low priority; costs tokens only.
- **Transcript-mining findings, 2026-12-20** (a read-only pass over all of
  `session-36.jsonl` and its 64 sub-agent transcripts; each cause read in the
  source, items 1, 2 and 7 re-checked on the tree):
- **`fetch` truncates pages at the output cap with no spooled copy.**
  `WebFetchTool::execute` (`crates/hrdr-tools/src/web.rs`) uses plain
  `truncate(text, cap)` with `cap` defaulting to `ctx.max_output`
  (`DEFAULT_MAX_OUTPUT`), where `shell` uses `truncate_saved` (full output
  spooled, path given). Main session: 20 of 33 fetches cut, 464,719 bytes
  dropped; a plan-review sub-agent: 26 of 33 cut, 701,707 bytes; a research
  sub-agent fell back to 38 `curl | grep | sed` shell calls. Fix: route `fetch`
  through `truncate_saved` (and/or an `offset` argument); consider a larger
  default for pages.
- **Id arguments given as strings are refused, with a misleading error.**
  `agent_release`, `agent_cancel` and `agent_peer_access` read
  `args.get("id").and_then(|v| v.as_u64())` (`delegation.rs`), so `"26"` fails
  ("needs an integer `id` … Running now: #1, #3" while rejecting `"3"`); the
  todo tool's `parse_link` already accepts `"3"`/`"#3"`. 8 failed
  `agent_release` calls, 6 never retried, so those finished runs stayed
  retained; 2 failed `agent_steer`. Fix: one shared id parser for every id
  argument (`N`, `"N"`, `"#N"`, `"task#N"`), and an error that echoes the value
  and type received. Belongs with the session id-space rework above.
- **Sub-agent run records get a wrong or missing `finished_at`.** Only 13 of 64
  `subagent_runs` in `session-36.json` carry `finished_at`; run #35 from the
  previous process was stamped at the moment `agent_cancel {"id":35}` cancelled
  a background _shell_ with the same id in the new process. Causes (read in
  code): `release_one_locked` aborts the worker before its settle-time
  `finish_subagent_run` runs, so a released run is never stamped; the cancel
  path calls `finish_subagent_run` without checking the task kind, and
  `AgentRegistry::finish_subagent_run` falls back to an adopted record from an
  earlier process. Inferred, not observed: `restore_subagent_run` treats a
  missing `finished_at` as "settled now", so released runs can be re-adopted on
  resume past their retention window. Fix: stamp on release; only `Task` kinds
  stamp; an adopted record is never stamped by this process. The session id
  space removes the cross-process id collision itself.
- **The parent cannot see what a running sub-agent is doing.** A coder ran
  `gatr job` in the foreground behind another session's perf lock until its 1200
  s timeout; the main agent could only guess from file mtimes and the owner had
  to explain it. `task_output`/`task_list` were removed (605ce63);
  `running_tasks_hint` and the steer reply carry labels and ids only. Fix: add
  the current tool, its elapsed time and last output line to
  `running_tasks_hint` and the steer reply (or a read-only `agent_status`), and
  tell the prompt that a `gatr job` that may wait on a lock runs with
  `background: true`.
- **"Changed on disk, modified by X" often names the wrong command.** The
  background `shell` path snapshots `tracked_sigs()` at start and calls
  `note_modifying_command` at exit, blaming itself for every change made during
  its lifetime (`docs/backlog.md` "modified by `gh run watch …`" after a
  prettier run; 13 similar cases in sub-agents), and `shorten_command` cuts the
  `&& prettier --write README.md` stage that actually wrote the file. Fix: no
  attribution from background commands (or "changed while `X` was running"), and
  keep the stage naming the file when shortening.
- **Stale `waits_on` links reject the whole `todo` call.** 9 rejected calls: 5
  used a list position as `waits_on_todo` (real ids were #135+), 4 pointed
  `waits_on` at a task that had already finished; `invalid_watch_links` refuses
  the call over one stale link. Fold into the todo rework: a link to a finished
  task is dropped with a note rather than refusing, and `todo_create` returns
  ids so later links can name them.
- **A leading `~` in a path is not expanded.** `resolve_under`
  (`crates/hrdr-tools/src/lib.rs`) joins any non-absolute path onto the cwd, so
  `read ~/.cargo/...` became `<cwd>/~/.cargo/...`, and a `write` would create a
  literal `./~` directory. One occurrence. Fix: expand a leading `~/` to the
  home directory there.
- **Prompt: docs-only backlog/plan edits sat uncommitted beside slice code.**
  The owner asked three times in a row why they were not pushed.
  `templates/committing_main.md` says to record requests in the backlog at once
  but not to commit and push docs-only changes separately while slice code is
  uncommitted. Fix: add that rule beside the backlog bullet. Goes with the
  small-slices prompt edit.
- **Minor:** the goal was re-`add`ed 17 times just to bump a "slice N/10"
  counter in its text (about 900 characters each) — a goal edit op or a cadence
  counter would avoid it.
- **The agent seam is transport-agnostic (owner, 2026-12-20).** Everything a
  frontend does with an agent — commands in (prompts, slash commands, cancel,
  model switch, approvals/`ask` answers) and events out (the `AgentEvent`
  stream, state and usage) — goes through one agent interface carried by a
  transport. A local session uses an in-memory transport; the hub uses the hub
  protocol (TCP over the network with Noise IK + Ed25519 auth). The TUI and the
  hub PWA are then two clients of the same interface: nothing in the agent knows
  which one is attached, and nothing in either client reimplements agent logic.
  Builds on the messaging seam's `Transport` / `InProcess` / `NetworkTransport`
  (`seam.rs`, plans 01/03) rather than a second mechanism. Today the TUI drives
  the agent directly (`Arc<Mutex<Agent>>`, `TurnMsg`, `CommandHost`) and the hub
  reaches it only through the TUI (`App::forward_agent_event_to_hub`, hub
  commands routed through TUI slash handling), which is why hub parity keeps
  needing per-event forwarding work. Goes with the typed input queue (both
  decide what a command is and how it queues), the transcript core and
  hub-as-network-stack rules in [plan 24](plan/24-transcript-core.md), and the
  seam review, which should size it into slices.
- **The messaging seam is transport-agnostic in fact, not only in type (owner,
  2026-12-20).** Main ↔ sub-agent (and sibling) messages use the in-memory
  transport; main ↔ main uses local IPC on one machine and the network transport
  across machines; the caller names an `Address` and one router picks the
  transport. Today the `Transport` trait (`seam.rs`) has three impls —
  `InProcess`, local IPC (`impl Transport for Messaging`, `messaging/mod.rs`)
  and `NetworkTransport` (`messaging/network.rs`) — but `InProcess` is used only
  in tests: production in-session routes bypass `Transport` through bespoke
  `AgentRegistry` methods (`relay_subagent_to_main`, `enqueue`) that push onto
  mailboxes directly; local IPC refuses any non-main recipient and drops
  attachments, so same-session sub-agent messages are text-only (sub-agent
  `session_message` with `target: "main"` or a sibling target rejects
  `attachments`, and `AgentRegistry::relay_subagent_to_main` carries no peer
  attachments); and no router chooses a transport from the address, so each
  caller picks its path. Fix: route every message through one
  address-to-transport router, move the in-session paths onto `InProcess`, and
  carry attachments on every transport (or refuse them uniformly with one
  error). Trust tiers, `peer_access` gating and wake behaviour stay where they
  are, applied by the router rather than per path. Shares its transports with
  the transport-agnostic agent seam (entry above).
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
  `event_json` embed it). Goes in plan 24 Slices 1–2; the fold stays separate
  (its decline still holds).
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
- **Run state split across overlapping fields.** New in plan 21 Slice 6a-1
  (protocol v4, unreleased): `HubChildRegistration` carries `run_state` _and_
  `done` (mirrored as `HubSessionRecord.child_done`), with `done: true` paired
  with `run_state: Idle` — two fields for one fact; give `HubRunState` a
  finished state or drop `done`, before v4 is released. Also `BackgroundTask`'s
  `done`/`cancelled`/`delivered` booleans (status derived), and
  `PersistedBackgroundTask.kind`/`command_type` as strings hand-mirroring
  `BackgroundKind`/`ShellCommandType`. Fix: the v4 field first (next slice),
  then enum-typed persisted kinds.
- **ACP tool calls carry backend shapes into the transcript.** `turn_loop` puts
  ACP `ToolCall.title` (free prose) into `ToolStart.name` and drops `kind`, so
  everything keyed on tool name (`tool_display`, `is_always_full_tool`, TUI
  group summaries) misreads ACP calls; ACP `SessionUpdate::Plan` replaces the
  whole todo list (`acp_plan_entries_to_todos`), crossing plan 25. Fix: map ACP
  `kind` to a canonical tool category at the ACP boundary; `title` is the
  display label only.
- **`HubEvent::UserMessage` is dead.** Emitted only in `client.rs` tests; the
  PWA's `switch (ev.kind)` has no case and the TUI drops `Steered`. Goes with
  the canonical event above.
- **Steer naming outlives the steer variant.**
  `registry::PromptDelivery::Steered` and `PaneStatus::Running`'s "mid-turn
  steering" doc; rename in the steer removal slice (plan 27 Slice 1).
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
  `child_label`/`child_done`/`children`, `derive_child_hub_session_id`)
  duplicates the session store. Plan 24 Slice 5 and plan 28 Slice 5.
- **Storage leaks for a future database backend:** `AgentRegistry` holds a
  concrete `TranscriptWriter = Arc<Mutex<TranscriptLog>>` attached by path;
  `BackfillSpec { path, end_offset }` / `read_transcript_prefix` /
  `TailTranscriptLoad.prefix_end_offset` are JSONL byte offsets, read by the TUI
  itself; `read_transcript_tail` budgets by turns where the hub needs size; file
  layout is rebuilt in `load_path_tail_first`, `Session::fork`,
  `resolve_transcript_path`, `inspect_transcript_retention`;
  `PersistedSubagentRun` keys runs by `transcript_dir: PathBuf` plus stem; four
  parallel event stores (`AgentEntry.events`, the `.jsonl`, the hub client
  replay, the hub server ring). Plan 24 Slice 1 audit and Slice 2.

## Priority order — decided 2026-12-20

**Bug fixes first, then refactors, then features** (owner, 2026-12-20). This
replaces the 2026-12-18 queue, which put features first; its items are kept in
tier 3 below. Each line names the entry that holds the detail. Keep every slice
small.

**Tier 1 — bugs, in this order:**

0. Before anything else, a small follow-up to 6a-1: one run-state field on the
   protocol v4 child registration (drop `done` or add a finished state), while
   v4 is unreleased.
1. Context-window/auto-compaction mismatch on a 1M model — slice A: drop a
   context probe answer for a model the agent has since left; slice B: the
   startup ordering invariant (no fresh session, probes or hooks before the
   auto-resume decision); slice C: re-derive a restored session's window before
   falling back to the saved one.
2. [Plan 25](plan/25-session-ids-and-todo-tools.md): the todo list is lost when
   the model replaces it after a compaction — the `todo_list` / `todo_create` /
   `todo_update` rework with one session id space (approved 2026-12-20) plus
   carrying todos and goals into the compaction continuation message.
3. The turn-end goal nudge ignores running background shell tasks.
4. Hub live defects
   ([Hub PWA and remote-control gaps](#hub-pwa-and-remote-control-gaps--2026-12-20)):
   tool calls do not render in the hub PWA; duplicate historical events after a
   hub restart or `Reset`; the inner scrollbar on reasoning expansion. (The
   missing backfill on connect is fixed by the durable store in tier 2.)
5. Sub-agent file-change notices/diffs appear in the parent's main transcript.
6. Ctrl+Enter flush stops the in-flight tool call instead of parking it and
   notifying the agent on exit.
7. Sub-agent cost is not aggregated into main session costing; session cost is
   not in durable transcript metadata.
8. Running shell-tail preview jiggles on narrow terminals when lines wrap.
9. Sub-agent run records get a wrong or missing `finished_at`; id arguments
   given as strings are refused (shared id parser, with the session id space).
10. `fetch` truncates pages with no spooled copy.
11. "Changed on disk, modified by X" names the wrong command; a leading `~` in a
    path is not expanded.
12. Smaller defects: a multi-line ANSI string sequence leaks its continuation
    lines; the status-line timeout kills the shell it started but not what that
    shell started; models keep sending `timeout_secs` below the default (reject
    unknown argument keys).

**Tier 2 — refactors, in this order:**

1. Remove the steer variant from queued-message handling (first slice of
   [plan 27](plan/27-input-queue.md); it was ordered to follow the release,
   which is now on hold, so it no longer waits for one).
2. [Plan 26](plan/26-messaging-router.md) — the messaging seam is
   transport-agnostic in fact: one address router, in-session routes on
   `InProcess`, attachments on every transport.
3. [Plan 27](plan/27-input-queue.md) — slash commands that interact with the
   model or transcript go through one typed input queue with regular messages
   (entry: "Slash commands that interact with the model or transcript bypass the
   message queue…").
4. [Plan 28](plan/28-agent-seam.md) — the agent seam is transport-agnostic: one
   agent interface over an in-memory transport locally and the hub protocol
   remotely (sized by the seam review; goes with the typed input queue).
5. Shared transcript core across TUI, hub PWA and future hub renderers —
   [plan 24](plan/24-transcript-core.md), including the hub writing durable
   transcripts in the TUI's session format. This is what fixes the missing hub
   backfill on connect, offline cold selection and the dropped event kinds in
   TUI hub forwarding.
6. Group thinking and tool calls into transcript sections — built on the plan 24
   core, not as separate TUI/PWA logic.
7. Hub child-session follow-ups (plan 21 Slice 6: 6a-2 TUI forwarding, 6a-3 PWA
   child views, durable child history), aligned with the plan 24 core and
   storage slices.
8. Terminal migration to `ttyr 0.3`
   ([details](#terminal-migration-to-ttyr--requested-2026-12-11)); it also fixes
   the Windows cursor flicker.
9. Prompt edits (`crates/hrdr-agent/src/templates/`, could go any time, each a
   small slice): a small-slices / small-commits rule; commit and push docs-only
   backlog/plan edits on their own while slice code is uncommitted; explain the
   user-message timestamp prefix; and the backlog/docs rules below, replacing
   `committing_main.md`'s current instruction to keep "something considered and
   declined" in the backlog (owner, 2026-12-20).
10. Sub-agent visibility for the parent: current tool, elapsed time and last
    output in `running_tasks_hint` and the steer reply.
11. Delete the back-compat paths that break "no migration before 1.0" (one slice
    per path; entry under "Seam review findings").
12. `AgentEntry.model: ModelRef` and one model string on the hub wire; ACP tool
    calls mapped to canonical tool categories at the ACP boundary.

Larger refactors that stay below these until one of them is chosen: parse shell
commands instead of regex-matching them, and one permission evaluator in place
of four ([Peer comparison](peer-comparison.md#ideas-gated-on-a-trigger)).

13. **Backlog and docs follow infr's rules** (owner, 2026-12-20; source:
    `kryptic-sh/infr` `AGENTS.md` "How the docs are organized"). The rules are
    in hrdr's `AGENTS.md` and `docs/README.md`; left: the same rules in the hrdr
    system prompt (item 9), and deleting plans 04 and 05, which are shipped and
    still on disk (leftovers to the backlog, what they established to the owning
    doc). **Then the release** (owner, 2026-12-20). The next BCTP cut waits
    until tiers 1 and 2 have all landed — the owner confirmed that includes the
    thinking/tool grouping, the hub child-session follow-ups and the `ttyr`
    migration, so it carries every bug fix (the context-window fixes, the todo
    rework and the rest of tier 1) and every seam refactor (tier 2, plans 24–28
    and the seam review's slices). After the cut, update the local install with
    `paru` (`hrdr-bin`, already the only install) without restarting the running
    session or hub (the owner restarts it).

**Tier 3 — features, after tiers 1 and 2** (order inside the tier is still the
2026-12-18 one where it set one):

- Vim mode UX ([details](#vim-mode--proper-support-requested-2026-10-18)).
- Durable session-scoped error/warning panel (`F2` + `/errors`)
  ([details](#older-open-items)).
- Native `gemini://` API-key provider; Grok (xAI) provider and `grok-acp`.
- Hub remaining parity: bounded-by-size initial transcript with lazy load,
  remote slash/`!` command output, push session-list stream, reasoning stats
  without reasoning text, offline non-PWA stream behaviour, headless hub client
  decision, hub image/document attachments (with plan 18).
- Image and document input ([plan 18](plan/18-images.md)).
- Agent identity awareness; main-agent tool to switch a sub-agent's model;
  `agent_usage` tool; OpenCode Go usage limits and Command Code cache-auto/usage
  in `/usage`.
- TUI: hover as a background change with a clickable scrollbar; generation stats
  without verbose; `/limit` for sub-agent caps; `/memories`; command-agnostic
  autocomplete; hudr 0.5 quota gauge integration.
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

- **Tool calls do not render in the hub PWA (live defect).** The TUI forwards
  `ToolStart`/`ToolOutput`/`ToolEnd` and the PWA handles all three, yet tool
  cards are missing in the live UI; reproduce end-to-end and fix (likely
  live-only history, outbox/ring eviction under uncoalesced deltas, a missed
  start, or a PWA runtime error), with regression coverage. Planned in plan 21
  Slice 11.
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
  forwards. The durable JSONL holds only the agent-event fold, not frontend
  display chrome (`Header`, `Stats`, `Diff`, frontend notices). Planned in plan
  21 Slices 3-6.
- **Remote slash and `!` command output is not captured remotely.** Hub prompts
  route through the TUI's slash/`!` handling, but output/errors land in local
  toasts/popups or detached background delivery instead of the hub transcript,
  and interactive commands have no non-interactive form. Command classification,
  authorization and confirmation policy are also undefined. Planned in plan 21
  Slices 12-13.
- **Hub reasoning expansion has an inner scrollbar.** The `.reasoning-body`
  block caps height and scrolls internally; render reasoning full-height so only
  the transcript scrolls. Planned in plan 21 Slice 11.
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
- **Detaching a running call — two presentation leftovers.** Live log routing
  for an already-running call (the final result is complete; the live tail is
  not), and a parked call's transcript block is still settled as interrupted by
  the abort while its panel row says running — decide how the block should read
  ("moved to background #N"). Evidence: `App::interrupt_and_flush`,
  `ToolContext::park_intent`, the `BackgroundKind::Tool` entry.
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

The TUI still runs on crossterm 0.29 (`CrosstermBackend`, `EventStream`, raw
mode, alternate screen, titles, the PTY tests); ttyr 0.3 is used only by
`hrdr-editor` to convert crossterm key events for hjkl-engine 0.47.

ttyr 0.3 ships a `TtyrBackend` that replaces `CrosstermBackend` (`ratatui`
feature), plus events, terminal modes (including synchronized output, mode 2026,
with a support query), cursor and style commands, and a reader/waker. Scope for
hrdr: swap the backend; replace `EventStream`, `crossterm_winapi` and the
Windows VT reader where ttyr covers them; move raw mode, alternate screen,
bracketed paste, mouse capture, keyboard enhancement, the title and the cursor
backend onto ttyr; port the PTY tests (`apps/hrdr/tests/tui_pty.rs`,
`headless_tty.rs`); then the `hrdr-editor` crossterm→ttyr key adapter can go
away (the editor receives ttyr events directly). Align on ttyr 0.3 (tmxr/hjkl
pin 0.2). Not started.

**Decided 2026-12-11:** the cursor-flicker fix waits for this migration; ttyr's
backend and cursor handling may remove the issue outright, so re-check then
before writing any crossterm-specific fix; visual confirmation in Alacritty and
Windows Terminal is still outstanding. Diagnosis:
[tui.md](tui.md#cursor-flicker).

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
  (`proc.rs`), still unexplained.

## Owed right now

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
  - **The timeout kills the shell it started, not what that shell started.** A
    `statusline_command` that backgrounds a child (`hudr &`, a wrapper script
    that forks) keeps it alive past the 2 s timeout and past a panic in the
    runner: `tokio::process` kills the child it owns, and `kill_on_drop` covers
    only that one process. The payload is written to its stdin and stdout is
    closed with the pipe, so the orphan usually exits on its own — but nothing
    enforces it. Fix: put the child in its own process group (Unix
    `setsid`/`process_group`) or a Windows Job object and kill the group; the
    docs' "killed at the timeout" wording stays scoped to the shell until then.
  - **A panicking status-line runner does not mark the terminal lost.** The
    `caught()` guard turns a panic into an error, but the process-global panic
    hook has already left the alt screen and dropped raw mode; unlike a
    panicking turn nothing sets `terminal_lost`, so the TUI would keep drawing.
    Nothing in `run` can panic today, so this is a completeness note rather than
    a live bug.

- **A multi-line ANSI string sequence leaks its continuation lines.**
  `hrdr_tools::ansi::clean` runs per line, so a DCS/OSC payload that spans lines
  drops only the introducer's line and the rest prints as text. Rare in shell
  output; fixing it needs the cleaner to run over a chunk before lines are
  split, or to carry an "inside a string sequence" state between lines.

- **Tracked elsewhere, not here:** the Codex catalog compatibility pin
  (`CODEX_CATALOG_COMPAT_VERSION`) is GitHub issue #2, still open there.

- **Slash commands that interact with the model or transcript bypass the message
  queue and are refused mid-turn instead of queued.** Observed 2026-12-18:
  `App::submit_input_routed` dispatches slash commands before the busy branch,
  so `/model` opens the picker mid-turn but the switch is refused
  (`busy_generic`). The owner's direction, the current-tree findings, the
  scenarios and the ordering rules are in [plan 27](plan/27-input-queue.md).

- **Sub-agent file-change notices/diffs appear in the parent's main
  transcript.** Observed 2026-12-18 (not yet fixed or root-caused): while a
  sub-agent edits files, the change entries show in the parent main pane
  transcript as well as the sub-agent's; they belong only in the sub-agent's
  pane transcript. Relevant path to check: main `App::apply_event` drives
  `FileWatchTracker::on_tool_start`/`on_tool_end` and
  `emit_watched_file_changes` pushes `Entry::system` / `Entry::diff` into the
  active (main) transcript, while sub-agent runs record their `AgentEvent`s on
  their own `live_key` in `delegation.rs`. The file watcher is shared per cwd,
  so a background sub-agent's edits can also be picked up by the main watcher's
  flush; attribution/emission needs to be per pane (or restricted to the agent
  whose tool call made the change).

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

- **System prompt should explain the user-message timestamp prefix.** Every
  user-role turn is prefixed by `timestamped_user_message` with
  `[YYYY-MM-DD HH:MM:SS ±HH:MM] `; the model should be told the stamp is context
  only and not part of the actual message the user wrote. Add that note to the
  base system prompt (`crates/hrdr-agent/src/templates/base.md`). Not yet
  implemented.

- **Image/document input: pasted file paths become `@path` mentions and `read`
  supports media.** Requested 2026-12-18; planned in
  [plan 18](plan/18-images.md), which holds the verified gaps (`App::on_paste`
  keeps a pasted path as text; `read` rejects non-UTF-8; `check_attachments`
  limits attachments to user messages). **Hub parity:** when this lands, hrdr
  hub must also support image and document attachments end to end (plan 21
  Slice 15) rather than being text-only. Not implemented.

- **OpenCode Go usage limits are missing from `/usage`.** Requested 2026-12-18.
  Today `/usage` renders `go` as `ProviderBilling::Metered` with local 7d/30d
  ledger totals only (`provider_usage.rs` has no `go` branch), while
  `QuotaWindow` and `format_progress_bar`/`format_reset_countdown` can already
  render the 5-hour, weekly and monthly windows the dashboard shows. Needs a
  data-source/authentication decision (console/account endpoint vs partial 429
  capture; what each exposes: [providers.md](providers.md#usage-sources)), a
  `go` fetcher returning `ProviderBilling::Subscription` with three windows
  (keep `go` distinct from `zen` despite the shared `opencode` auth store), and
  a note that the status-bar badge shows only the first two windows while
  `/usage` shows all. Not implemented.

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

- **`agent_usage` tool: expose `/usage` data to the orchestrator/main agent.**
  Requested 2026-12-18: a new `agent_usage` tool giving the same information
  `/usage` gives so the main agent can make decisions about which model/provider
  to use. `/usage` currently renders (TUI-only `render_usage_page` in
  `crates/hrdr-tui/src/app/commands.rs`) session totals (focused provider/model,
  tokens in/out, context usage, sub-agents, cost, cache read/write) plus
  `ProviderUsageSnapshot` rows from `collect_connected_provider_usage`
  (`crates/hrdr-agent/src/provider_usage.rs`) — quota windows, balances, and
  local 7d/30d ledger totals. Needs a shared data formatter in `hrdr-agent`/
  `hrdr-app` (the TUI renderer cannot be called from the agent), a read-only
  tool registered like `models`, and a decision on live refresh vs cached
  snapshots (`/usage` refreshes asynchronously; a tool call is inside a turn and
  must bound latency/network use). Should report errors/staleness explicitly and
  never include secrets. Not implemented.

- **Command Code cache-auto and usage gaps.**
  `resolve_cache_mode`/`is_anthropic_native` detect Anthropic by host only, so
  Command Code's Claude models (`detect_backend_for_model` →
  `Backend::Anthropic`) do **not** auto-enable prompt caching; explicit
  `prompt_cache = "on"` works. Decide whether auto caching should follow the
  backend rather than the host. `provider_usage.rs` has no Command Code fetcher,
  and Command Code exposes no usage route
  ([providers.md](providers.md#usage-sources)). Not fixed.

- **Running shell-tail preview jiggles on narrow terminals when lines wrap.**
  Reported 2026-12-18: while a shell command runs, the live tail block changes
  height by 1–2 rows on a smaller terminal. `preview_tail` in
  `crates/hrdr-tui/src/ui.rs` takes the last `TOOL_RESULT_PREVIEW_LINES` logical
  lines without knowing the render width; the transcript wraps long lines, so
  output changes alter the wrapped row count and shift/jiggle the layout below.
  Desired design (user, 2026-12-18): split it in two parts — the lower-level
  `preview_tail` returns the exact logical lines, and the transcript renderer
  wraps them at the available width then prunes surplus lines from the top of
  the wrapped render so the block always occupies exactly the same number of
  display rows. On a wider terminal, fewer lines wrap so more logical lines are
  visible in that same row budget. Tests at narrow/wide widths for stable row
  count and more lines on resize. Not fixed.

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

- **Update hudr dependency and integrate hudr's new status-bar feature after its
  release.** hudr 0.5.0 is published; `crates/hrdr-tui/Cargo.toml` still says
  `hudr = "0.4.2"`. Update the dependency with the project's cargo command and
  expose hudr's quota gauge (`hudr::config::QuotaGauge::{Remaining, Used}`,
  `[segments.quota] gauge = "used"`, settable through `Config::apply_value`, so
  through hrdr's `[hudr]` table) in `hudr_status.rs` and the status-line payload
  (`hrdr-app/src/statusline.rs`), with tests. Not implemented.

- **Ctrl+Enter flush stops the in-flight tool call instead of parking it and
  notifying the agent on exit.** Reported 2026-12-18: pressing Ctrl+Enter on a
  queued message kills/stops the current tool call; it should instead move that
  tool call to the background, send the queued user message, and have the
  background tool notify the agent when it exits. Current path to review:
  `App::interrupt_and_flush` (`crates/hrdr-tui/src/app.rs`) stores
  `ParkIntent::Park` and calls `abort_in_flight_turn`; `ToolBatchGuard::drop`
  (`crates/hrdr-agent/src/turn_loop.rs`) calls `park_tool_call` for
  `Tool::detachable()` tools (`shell`, web, MCP) and `wait_out_tool_call` for
  non-detachable ones; `park_tool_call` pushes a
  `hrdr_tools::BackgroundTask { kind: BackgroundKind::Tool, .. }` entry and
  spawns a collector that sets `done`/`result`/`finished_at`. Verify why the
  observed tool was stopped (detach flag, guard/drop vs abort ordering,
  `park_waitouts`), and ensure a parked tool's completion notifies/wakes the
  agent and delivers its result via the normal background-report path
  (`maybe_deliver_background`/`drain_background`, `BackgroundKind::Tool`
  report-is-owed); add an e2e test with Ctrl+Enter + a running detachable shell
  and queued message: tool survives in background, queued message runs, exit
  wakes/notifies the agent. Not fixed.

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
  the workspace suite with `--no-fail-fast` into a log file. What was ruled out:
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
