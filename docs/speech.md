# Speech: text-to-speech and speech-to-text

Parked design and licensing research for speech in hrdr. There is no speech,
TTS, STT or audio code or dependency in the workspace today; the owner decision
is tracked in [speech-stt-tts.md](backlog/speech-stt-tts.md).

## Current-tree facts (verified 2026-12-25)

- Config/data roots: agent config in `crates/hrdr-agent/src/config/`
  (`AgentConfig`, `config_dir()` = `hjkl_xdg::config_dir("hrdr")`), frontend
  display settings in `crates/hrdr-app/src/config.rs`
  (`UiConfig`/`UiFileConfig`), shared data under `hjkl_xdg::data_dir("hrdr")`
  (for example `sessions_dir()`) and cache data under
  `hjkl_xdg::cache_dir("hrdr")` (for example `chatgpt_plan_models.json`).
  Proposed speech model/cache paths should follow these roots.
- The TUI is `crates/hrdr-tui` (with `crates/hrdr-editor` for the editor), the
  headless frontend is `apps/hrdr/src/headless.rs`, the hub server is
  `crates/hrdr-agent/src/hub/server/` and the Svelte 5 PWA is
  `crates/hrdr-agent/web/hub/`.
- The hub wire protocol is `HUB_PROTOCOL_VERSION = 7` with serde
  `deny_unknown_fields`; adding speech capabilities/commands/audio frames is a
  protocol change (see [hub.md](hub.md) and
  [hub-tui-parity](plan/hub-tui-parity.md)).
- No audio crate (`cpal`, `rodio`, `rubato`, `hound`, `sherpa-onnx`, `ort`,
  `whisper-rs`, `vosk`) is a workspace dependency. Adding one is a
  new-dependency decision for the owner.

## Shared speech architecture (proposed, none implemented)

Speech belongs to hrdr's core, so TUI, headless, hub and PWA consume the same
engine/model/config seam; there is no hub-only or PWA-only implementation. A
separate `hrdr-speech` crate (`publish = false` or an explicit publishing
decision) is an alternative to a core module `crates/hrdr-agent/src/speech/` if
native dependency or feature-gating pressure makes it worthwhile.

- **Config** (`SpeechConfig`, loaded in `AgentConfig` with CLI/env overrides):
  proposed keys shared by TTS and STT are `tts_enabled`, `tts_engine`,
  `tts_voice`, `tts_language`, `tts_speed`, `tts_model_dir`,
  `tts_auto_download`, `tts_max_chars`, `stt_enabled`, `stt_engine`,
  `stt_model`, `stt_language`, `stt_model_dir`, `stt_auto_download`,
  `stt_capture_mode`, `stt_silence_ms`, `stt_max_utterance_secs`,
  `stt_vad_enabled`, `stt_submit_after_transcription` and `speech_models_dir`.
  Matching `HRDR_TTS_*`/`HRDR_STT_*`/`HRDR_SPEECH_*` env vars and kebab-case CLI
  flags need owner-approved final names.
- **Engine boundary:** `SpeechEngine` (or separate `TtsEngine`/`SttEngine`
  sharing a base contract) with `capabilities()`, availability checks and typed
  errors (`EngineUnavailable`, `ModelMissing`, `LicenseNotAccepted`,
  `ModelCorrupt`, `DeviceUnavailable`, `PermissionDenied`, `Cancelled`,
  `InvalidRequest`). Deterministic fake engines/capture sources keep tests
  independent of audio hardware and let backends be swapped without changing
  TUI/hub/PWA callers.
- **Model management:** a `ModelManager` / `ModelSpec` registry (id, engine,
  language, source URL, SHA-256, byte size, license/terms, destination under
  `speech_models_dir`). Never download silently: `auto_download` is explicit
  opt-in, downloads land atomically with checksum verification, and a license
  gate refuses incompatible/non-commercial/unknown-license weights unless the
  owner explicitly accepts recorded terms. No unverified sizes/URLs committed.
- **Audio abstractions:** `AudioFormat` (rate/channels/sample format), output
  sink and capture source, resampling helpers. Backends may be linked libraries
  or separately installed external executables behind the same engine contract;
  device/permission failures are explicit and never silently reported as
  success.
- **Privacy and failure rules:** local-only and no-network by default; audio and
  transcripts never go to a remote service unless an explicit remote provider is
  configured; logs and errors never carry audio or sensitive text; missing
  devices, unsupported platforms, missing models and unavailable engines surface
  a user-visible error/notice, never a fake success or panic.

## Text-to-speech research

- **Backend:** proposed target is **Kokoro-82M** (Apache-2.0 weights, 8
  languages/54 voices, 82M parameters) via the Apache-2.0 `sherpa-onnx` Rust
  crate or ONNX Runtime `ort` (MIT OR Apache-2.0, pre-release `2.0.0-rc.15` no
  stable release, so API/pinning stability is a trade-off). Kokoro's Python
  reference uses `misaki` G2P and optionally `espeak-ng`.
- **Licensing policy:** **GPL libraries are not linked or bundled in-process.**
  `espeak-ng` is GPLv3; if multilingual G2P genuinely needs it, run it only as
  an explicitly separately installed external dependency under an owner
  decision, never vendored/linked. Prefer pure-Rust/`misaki`/English-lexicon
  G2P. **Piper** (`OHF-Voice/piper1-gpl`, GPL-3.0-or-later engine, restricted
  voice dataset chains) is avoided; even a VITS voice run via sherpa-onnx does
  not remove those weight/licensing restrictions. **Chatterbox** is MIT but
  heavier/Python-centric and deferred/not selected.
- **Playback:** proposed `cpal` (Apache-2.0) output with optional `rodio` (MIT
  OR Apache-2.0), `rubato` (MIT OR Apache-2.0) resampling and `hound`
  (Apache-2.0) WAV fixtures; no-device/busy/permission/unsupported-format errors
  must be explicit.
- **TUI/headless UX:** speak a completed reply/segment (never every streaming
  token), coalesce/queue and support stop/interrupt; skip or summarize fenced
  code, tables, URLs and markdown chrome per policy and bound by
  `tts_max_chars`; respect vim/focus and toast model/device errors. Headless
  defaults to off and either plays through the host device when explicitly
  enabled or refuses explicitly. Real audio hardware remains a manual test gap.
- **Hub/PWA:** inherit capabilities/commands from core; decide browser Web Audio
  playback versus hub-host playback versus both, codec/streaming transport,
  bounds, cancellation and privacy.

## Speech-to-text research

- **Backends:** recommended baseline is Apache-2.0 `sherpa-onnx` 2.0.4 with
  streaming Zipformer and/or non-streaming Parakeet/Moonshine/SenseVoice models;
  alternatives are **whisper.cpp** via `whisper-rs` 0.16.0 (Unlicense/MIT
  wrapper, offline multilingual CPU/GPU with chunked/VAD rather than native
  streaming) or **Vosk** 0.3.1 (MIT wrapper, Apache-2.0 toolkit, ~50 MB
  streaming models/20+ languages, per-model licenses vary, lower accuracy).
  **Moonshine** code and English streaming models are MIT, but legacy
  non-English non-streaming models use a non-commercial Community License and
  are excluded unless separately decided. Verify every model weight license and
  first-build native-lib download/static linking in CI.
- **Capture and endpointing:** capture behind the shared audio abstraction
  (`cpal` + `rubato` + optional `hound` WAV fixtures as above), bounded by
  `stt_max_utterance_secs`; support push-to-talk and continuous listening with
  VAD/endpointing (proposed Silero VAD, MIT, via sherpa-onnx or standalone after
  dependency review), `stt_silence_ms` hangover, optional VAD that degrades to
  explicit push-to-talk, and cancellation on stop/error.
- **Transcription pipeline:** streaming partial transcripts as previews only (or
  final-only for non-streaming engines), final replaces partial, bounded output,
  language/model selection and typed error mapping; never auto-send partial text
  to the model.
- **TUI/headless UX:** push-to-talk/continuous capture with configurable key
  binding and recording indicator, partial preview, insertion at cursor or
  submit-after-transcription, vim/focus/modal handling, sub-agent routing, no
  input loss on failure/cancel. Headless has no composer and refuses STT
  explicitly rather than pretending to listen. Real microphone checks are a
  documented manual gap.
- **Hub/PWA:** inherit capabilities/commands from core; decide browser capture
  (Web Audio/MediaRecorder) uploaded to hub versus hub-host capture, codec/
  streaming/whole-utterance transport, limits/ordering/cancel/backpressure,
  permissions/privacy/offline behaviour and whether any audio is retained.

## Open decisions

All open owner calls are recorded in
[speech-stt-tts.md](backlog/speech-stt-tts.md): whether to build speech at all,
TTS backend/G2P packaging (including the GPL policy), STT backend/model and
language set, model download/cache/size/license policy, TUI triggers/key
bindings, hub/PWA audio transport, privacy/permissions/offline behavior,
config/CLI naming, and feature gating/crate boundary.

## Considered and deferred

- **Server/PWA-only TTS or STT implementations** are out of scope: all speech
  lives in hrdr's core so headless/TUI/hub/PWA share one engine/model/config
  path.
- **Remote TTS/STT provider integration** is deferred pending an explicit owner
  decision and a concrete provider; local-only, network-free is the baseline.
- **GPL/native engines in-process:** Piper, espeak-ng and other GPL libraries
  are never linked or bundled; any external executable requires an explicit
  owner decision and separate installation. Moonshine's non-commercial legacy
  weights stay excluded; Chatterbox stays unselected.
