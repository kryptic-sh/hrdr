# 23 — Speech-to-text (draft)

Status: **draft** — parked for owner discussion 2026-12-20; no slices
implemented.

Speech-to-text (STT) transcribes spoken input into hrdr’s composer (or a
configured target) through a local-first core speech subsystem. This plan and
[22 — Text-to-speech](22-text-to-speech.md) share one speech engine/model/config
seam; they are related but separately implementable (STT does not require TTS or
vice versa). **Speech lives in hrdr’s core speech subsystem and the hub inherits
it by design** — there is no hub-only or PWA-only implementation. TUI, headless,
hub and PWA are consumers of core capabilities, commands and audio abstractions.

## Current-tree findings (verified before writing)

- No speech, STT, audio capture/playback, or engine/model management exists in
  the tree today; no audio or ASR crate (`cpal`, `rodio`, `rubato`, `hound`,
  `sherpa-onnx`, `whisper-rs`, `vosk`) is a workspace dependency. Adding any of
  these is a new-dependency decision for the owner (AGENTS.md).
- Core configuration lives in `crates/hrdr-agent/src/config/` (`AgentConfig` in
  `mod.rs`, `config_dir()` in `persist.rs` = `hjkl_xdg::config_dir("hrdr")`),
  while frontend display settings live in `crates/hrdr-app/src/config.rs`
  (`UiConfig`/`UiFileConfig`). Shared data is under `hjkl_xdg::data_dir("hrdr")`
  (for example `sessions_dir()`), cache data under `hjkl_xdg::cache_dir("hrdr")`
  (for example `chatgpt_models.json` in
  `crates/hrdr-agent/src/chatgpt_models.rs`). Proposed speech model/cache paths
  should follow these roots.
- The TUI is `crates/hrdr-tui` (with `crates/hrdr-editor` for the vim/editor
  input path); headless `hrdr run` is in `apps/hrdr/src/headless.rs`; the hub
  server/PWA are `crates/hrdr-agent/src/hub/server/` and the Svelte 5 app in
  `crates/hrdr-agent/web/hub/`.
- The hub wire protocol is v3 (`HUB_PROTOCOL_VERSION`, `HubEvent`, `HubCommand`,
  `HubCapabilities`) and uses serde `deny_unknown_fields`, so adding speech
  capabilities/commands/audio frames is a protocol change (plan 21 Slice 3
  proposes v4; see [21 — Full hub ↔ TUI parity](21-hub-tui-parity.md)).
- Config naming follows the repo conventions in AGENTS.md: flat `snake_case`
  keys grouped by family (`stt_*`), unit suffixes (`*_secs`, `*_ms`,
  `*_max_bytes`), positive booleans, `HRDR_*` environment variables, kebab-case
  CLI flags and `DEFAULT_<KEY>` constants. Names below marked **proposed** do
  not exist yet.

## Shared speech architecture (with plan 22)

Plan 22 owns the canonical shared speech-seam specification and Slice 1; this
plan references the same spec and may port that seam as a prerequisite if STT
ships first rather than duplicating it. The shared seam is a proposed core
module `crates/hrdr-agent/src/speech/` (a separate `crates/hrdr-speech` crate is
an alternative if native dependency or feature-gating pressure makes it
worthwhile; a new workspace member must be `publish = false` or explicitly
decided under the workspace publishing rules). Proposed types, none implemented
yet:

- `SpeechConfig` (loaded in `AgentConfig`, with CLI/env overrides) — the
  canonical proposed key set shared by both plans: `tts_enabled`, `tts_engine`,
  `tts_voice`, `tts_language`, `tts_speed`, `tts_model_dir`,
  `tts_auto_download`, `tts_max_chars`, `stt_enabled`, `stt_engine`,
  `stt_model`, `stt_language`, `stt_model_dir`, `stt_auto_download`,
  `stt_capture_mode`, `stt_silence_ms`, `stt_max_utterance_secs`,
  `stt_vad_enabled`, `stt_submit_after_transcription`, `speech_models_dir`
  (shared model root), with matching proposed CLI flags (`--stt-model`,
  `--no-stt`, etc.) and `HRDR_STT_*`/`HRDR_TTS_*`/`HRDR_SPEECH_*` environment
  variables after the owner settles naming.
- `SpeechEngine` trait/abstraction (or separate `TtsEngine` and `SttEngine`
  traits sharing a base `Engine` contract) with `capabilities()`, availability
  check, and typed errors (`EngineUnavailable`, `ModelMissing`,
  `LicenseNotAccepted`, `ModelCorrupt`, `DeviceUnavailable`, `PermissionDenied`,
  `Cancelled`, `InvalidRequest`). The engine boundary makes capture and
  transcription testable with deterministic fake audio/backends and lets a
  backend (sherpa-onnx, whisper-rs, Vosk) be swapped without changing
  TUI/hub/PWA callers.
- `ModelManager` / proposed `ModelSpec` registry: model id, engine, language,
  source URL, SHA-256 checksum, byte size, license/terms metadata and
  destination under `speech_models_dir` (default under
  `hjkl_xdg::data_dir("hrdr")/speech` or cache dir — open decision). Models are
  never downloaded silently: `auto_download` is explicit opt-in, downloads land
  atomically with checksum verification, and a license gate refuses
  incompatible/non-commercial/unknown-license weights unless the owner
  explicitly accepts recorded terms. No hardcoded unverified sizes or URLs are
  committed before verification; each model entry is checked during its slice.
- `AudioFormat` (sample rate/channels/sample format), output sink/capture source
  abstractions and resampling helpers. STT reads PCM through a capture source;
  TTS writes PCM/encoded output through a playback sink. Shared helpers keep
  device/permission failures explicit; no silent fallback that reports success.
  Backends may be linked libraries (`sherpa-onnx`, `ort`, `whisper-rs`, `vosk`,
  `cpal`) or a separately distributed executable behind the same engine contract
  (process isolation, but packaging/licensing/process-lifecycle trade-offs).
  **GPL policy:** no GPL-licensed library is linked or bundled in-process
  (`espeak-ng` is GPLv3; Piper’s engine is GPL-3.0-or-later), and any external
  executable must be explicitly separately installed with owner approval, never
  bundled/linked. Check dependency maturity before choosing a backend (for
  example `ort` is currently pre-release `2.0.0-rc.15`, so pin/API-stability
  risk applies if selected).
- `SpeechCapabilities` reported by core to every consumer: engine/backend
  availability, configured model/language, whether model is present or
  downloadable, audio capture/output availability, and optional remote-provider
  status. Hub/PWA inheritance uses these capabilities and core commands; the
  audio transport is an open decision. STT and TTS share engine/model/config
  management but ship independently.

**Privacy and failure rules:** local engines and no network use are the default;
audio and transcripts are never sent to a remote service unless an explicit
remote provider is configured; logs/error messages must not contain audio or
sensitive transcripts; missing microphones/permissions, unsupported platforms,
missing models and unavailable engines fail loudly with a user-visible
message/notice, never as a fake success or panic.

## Slice order

### Slice 1 — Shared speech seam prerequisite (owned by plan 22)

- The canonical shared speech seam (engine/model config, `ModelManager`,
  registry/checksum/license gate, capability reporting and `SpeechConfig` keys)
  is specified and owned by plan 22 Slice 1; this plan references it and does
  not duplicate its implementation, tests or done criteria. If STT ships before
  TTS, port/land that shared seam as a prerequisite slice from plan 22, adapting
  only STT-specific parts there.
- STT-specific additions in later slices rely on the shared seam; any STT-only
  capability fields (capture availability, VAD state, transcription status)
  extend the shared `SpeechCapabilities` contract without forking the config or
  model manager.

**Done when** the shared seam from plan 22 Slice 1 is available for STT (landed
as its prerequisite) and STT-specific capabilities extend the same contract
without duplicate config/model ownership.

### Slice 2 — Audio capture and device abstraction

- Implement audio capture behind the shared abstraction (proposed `cpal`,
  Apache-2.0) with `rubato` (MIT OR Apache-2.0) resampling to the engine’s
  format and `hound` (Apache-2.0) for WAV fixtures/optional file input. Handle
  microphone permission, no input device, busy/unsupported device, hot-unplug
  and cancellation as typed errors surfaced to the UI (never as silent empty
  text/success). Headless/no-device environments return explicit errors.
- Keep capture frame buffering bounded (`stt_max_utterance_secs`), with clear
  overflow/truncation behavior; support deterministic fake capture sources for
  tests.
- Tests: fake capture source feeds PCM through resampling/format conversion;
  permission denied/no-device/device-lost errors; bounded buffer/utterance
  limits; cancel releases the device; WAV/fixture input path; sample-rate
  conversions; no-audio real-device smoke documented as manual/CI gap.

**Done when** capture is an isolated, cancellable, bounded abstraction with
explicit device/permission errors and deterministic tests, without requiring
real microphones in CI.

### Slice 3 — VAD, endpointing and capture modes

- Add endpointing/VAD (proposed **Silero VAD**, MIT, integrated through
  sherpa-onnx or a standalone implementation after dependency review) and
  configurable capture modes: push-to-talk (explicit start/stop) vs continuous
  listening with endpointing, silence/hangover (`stt_silence_ms`) and maximum
  utterance time (`stt_max_utterance_secs`). Clearly define what ends an
  utterance and how trailing silence/stop commands behave.
- VAD must be optional/configurable and degrade to explicit push-to-talk when
  unavailable; never discard audio silently. Feed finalized utterances to Slice
  4 with ordering and cancellation intact.
- Tests: fake PCM speech/silence sequences trigger start/end and hangover;
  push-to-talk start/stop/cancel; maximum utterance truncation/stop; VAD
  disabled/unavailable fallback; rapid stop/start ordering; no utterance lost on
  cancel/error paths; deterministic threshold/provider-independent behavior.

**Done when** VAD/endpointing and both capture modes are testable with generated
audio and have clear start/end/cancel semantics.

### Slice 4 — Transcription pipeline and engine backend

- Implement the proposed local STT backend behind the shared engine seam.
  Recommended baseline: Apache-2.0 `sherpa-onnx` Rust crate 2.0.4 with a
  per-language streaming Zipformer model and/or non-streaming Parakeet/
  Moonshine/SenseVoice models; alternatives: **whisper.cpp** (MIT) via
  `whisper-rs` crate 0.16.0 (Unlicense) for offline multilingual CPU/GPU with
  chunked/VAD rather than native streaming, or **Vosk** (Apache-2.0 toolkit,
  `vosk` crate 0.3.1 MIT wrapper, ~50 MB streaming models/20+ languages, per-
  model licensing varies, generally lower accuracy than Whisper/Parakeet).
  **Moonshine** code and streaming/English models are MIT, but legacy
  non-English non-streaming models use the non-commercial Community License;
  verify each model’s weights license before adding it. Verify first-build
  native-library download/static linking in CI for whichever backend is chosen.
- Implement the transcription pipeline: streaming partial transcripts vs final
  transcript (or final-only for non-streaming engines), bounded text output,
  language/model selection, cancellation while listening/transcribing, partial
  vs final ordering, error mapping (`ModelMissing`, `EngineUnavailable`,
  `Cancelled`, etc.). Do not auto-send partial text to the model; partials are
  previews only.
- Tests: fake engine partial/final ordering and replacement (final supersedes
  partial); final-only engine behavior; cancel mid-utterance/mid-transcription
  discards or stops cleanly with clear status; error/unavailable paths;
  language/model selection and validation; bounded output; no network unless
  remote provider is explicitly chosen; model license/checksum gate integration.
  Native backend compile/link/load covered per platform as available.

**Done when** audio utterances produce ordered partial/final text through the
shared core seam with cancellation, errors and model gates tested, and the
chosen backend is verified on the stated platforms.

### Slice 5 — TUI integration

- Wire push-to-talk and/or continuous capture to the TUI input path through core
  capabilities only: configured key binding (proposed configurable push-to-talk
  key, decided in Open decisions), recording indicator/status, partial preview,
  transcription inserted into the composer at the cursor or configured target,
  and configurable submit-after-transcription vs insert-only
  (`stt_submit_after_transcription` proposed). Respect current focus (composer
  vs modal/picker vs sub-agent pane) and vim mode: never steal keys or leave the
  editor in a broken mode; define behavior for Insert/Normal/Visual or
  modal-only focus before implementing.
- Ensure no input loss: existing draft text, cursor/selection, history and
  pending attachments are preserved; a failed/cancelled transcription leaves the
  draft untouched and reports the error clearly. Stop/interrupt key and turn
  cancellation release capture and cancel engine work. Headless `hrdr run` has
  no composer; document/refuse STT explicitly rather than pretending to listen.
- Tests: TUI e2e with fake capture/engine for push-to-talk insert, partial
  preview, final replace, submit-after-transcription, cancel/error preserving
  draft, focus/modal/vim-mode behavior, sub-agent pane routing, and no input
  loss. Real microphone/key-binding manual check is documented as a gap.

**Done when** TUI voice input is usable through core with clear status/errors,
configurable key/mode, preserved composer state and vim/focus tests.

### Slice 6 — Hub/PWA inheritance

- Advertise STT availability/configuration through shared capabilities (protocol
  v4 from plan 21 Slice 3 or equivalent negotiated extension; v3
  `deny_unknown_fields` requires v4 for new fields). The hub inherits STT from
  core **by design** — no separate hub/PWA engine.
- Decide and implement the audio transport: browser capture via Web
  Audio/MediaRecorder uploaded to the hub vs hub-host capture controlled by the
  PWA vs both; codec/sample rate/chunking/streaming vs whole-utterance upload,
  size/duration limits, ordering, cancellation and backpressure. Enforce plan 21
  Slice 13 authorization/confirmation and privacy rules (no audio persisted or
  logged by default unless explicit retention policy; permissions and
  browser/host microphone disclosure). PWA UI exposes capture state, partial/
  final transcript insertion into the composer (or submit), and clear
  permission/offline/unknown-session errors.
- Optional remote STT provider is an open decision; if implemented it must be
  opt-in with explicit disclosure of audio leaving the machine, credentials and
  limits, never the default.
- Tests: core capability -> hub API/SSE propagation; PWA controls/capture state
  under auth/confirmation and offline/unknown-session behavior; fake engine
  through hub/PWA path; audio upload/stream framing, ordering, limits, cancel
  and rejection tests (Node/Rust); no hub-only engine; browser capture/audio
  relies on the browser E2E decision (plan 21 Open decision 9).

**Done when** a remote PWA can see and use core STT under the chosen transport
with bounded frames, permissions/privacy and tests, and the engine remains
core-owned.

### Slice 7 — Verification, docs, cross-platform and closeout

- Verify Linux/macOS/Windows capture/permission/device behavior, native backend
  build/static linking, model cache paths and unavailable-microphone paths;
  report which platforms were actually run versus CI-only/manual. Validate
  first-build native-library download/static-linking in CI for the chosen
  backend.
- Update README/config docs, `CHANGELOG.md`, and resolve/record open decisions
  with trade-offs; clean temporary/build output. Follow the repo plan-closeout
  convention: update `docs/plan/00-index.md`, move any leftover gaps to the
  backlog (`docs/backlog/`), and delete this phase file
  (`docs/plan/23-speech-to-text.md`) once shipped.
- Tests: full speech seam + TUI + hub/PWA integration on fake capture/engine;
  real microphone/device smoke manually verified or explicitly listed as an
  unrun gap; no audio/transcript secrets in logs; model license/checksum gate
  covered end to end.

**Done when** STT ships through the shared core seam with tested failure paths,
documented cross-platform coverage/gaps, and no hub-only implementation.

## Open decisions

1. **STT backend and model/language set.** Options: `sherpa-onnx` Rust crate
   2.0.4 (Apache-2.0 toolkit, streaming Zipformer/non-streaming Parakeet/
   Moonshine/SenseVoice, cross-platform native libs, first-build download/
   static-linking verification needed) vs `whisper-rs`/whisper.cpp 0.16.0
   (Unlicense/MIT, offline multilingual CPU/GPU, chunked/VAD not native
   streaming) vs Vosk (smaller streaming models but varied per-model licenses
   and lower accuracy). Decide which model(s)/languages ship first, exact
   weights/checksum/size, and native-library packaging/CI validation. Trade-off:
   streaming latency/language coverage vs model size/build complexity.
2. **Local-only vs optional remote STT provider.** Default is local-only and
   network-free; a remote provider needs explicit opt-in, audio-egress
   disclosure/privacy, credential handling, cost/rate limits and provider error
   paths. Decide whether to support it or defer until a concrete provider
   exists.
3. **Model download/cache/size/license policy.** Decide default model root (data
   dir vs cache dir), explicit download command/flags, `auto_download` default,
   checksum/source pinning, size budget, cleanup/retention and consent flow for
   accepted licenses; no silent downloads, and verify every model weight license
   (including Moonshine’s non-commercial legacy models).
4. **TUI capture UX and key bindings.** Push-to-talk vs continuous listening
   defaults, push-to-talk key binding, recording indicator/partial preview,
   insert-at-cursor vs submit-after-transcription, interaction with vim modes
   and modal pickers, sub-agent pane routing, stop/cancel keys, and whether
   transcription can target commands/prompts differently. Trade-off: quick
   dictation vs surprising key/focus behavior.
5. **Hub/PWA audio capture and transport.** Browser Web Audio/MediaRecorder
   capture uploaded to hub vs hub-host capture controlled by the PWA vs both;
   codec/sample rate/streaming vs whole-utterance, frame size/duration limits,
   ordering/cancellation/backpressure, and whether any audio is retained. This
   depends on plan 21 protocol v4/Open decision 8 and browser E2E decision (plan
   21 Open decision 9).
6. **Privacy, permissions and offline behavior.** Microphone permission
   prompts/denial UX, whether audio is ever written to disk, no-network
   defaults, and offline/unknown-session behavior on the PWA.
7. **Config/CLI naming confirmation.** The proposed `stt_*`/`tts_*`/`speech_*`
   keys in the canonical `SpeechConfig` set in plan 22’s Shared speech
   architecture (including `stt_max_utterance_secs`, `stt_vad_enabled` and
   `stt_submit_after_transcription`), env vars and CLI flags need owner
   approval/final names per AGENTS.md before implementation; both plans use the
   same key set.
8. **Feature gating and crate boundary.** Feature-gate native engines in
   `hrdr-agent` vs a new `hrdr-speech` crate (`publish = false` or explicit
   publishing choice), and whether engines are optional at build time so a
   default build has no native audio dependencies. Trade-off: build simplicity
   vs default dependency footprint.

## Considered and deferred

- **Moonshine non-English legacy models** are non-commercial and excluded unless
  a separate license decision allows them; the MIT streaming/English models
  remain potential sherpa-onnx choices. **Vosk** stays an alternative for small
  streaming models only if its model licenses and accuracy fit the chosen scope.
- **Server/PWA-only STT implementations** are explicitly out of scope: all
  speech lives in hrdr’s core speech subsystem so headless/TUI/hub/PWA share one
  engine/model/config path.
- **Remote STT provider integration** is deferred pending an open decision and a
  concrete provider; the local-first path is the baseline.
