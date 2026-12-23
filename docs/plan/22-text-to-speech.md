# 22 — Text-to-speech (draft)

Status: **draft** — parked for owner discussion 2026-12-20; no slices
implemented.

Text-to-speech (TTS) reads hrdr replies and other supported text aloud through a
local-first core speech subsystem. This plan and
[23 — Speech-to-text](23-speech-to-text.md) share one speech engine/model/config
seam; they are related but separately implementable (TTS does not require STT or
vice versa). **Speech lives in hrdr’s core speech subsystem and the hub inherits
it by design** — there is no hub-only or PWA-only implementation. TUI, headless,
hub and PWA are consumers of core capabilities, commands and audio abstractions.

## Current-tree findings (verified before writing)

- No speech, TTS, audio playback/capture, or engine/model management exists in
  the tree today; no audio crate (`cpal`, `rodio`, `rubato`, `hound`,
  `sherpa-onnx`, `ort`, `whisper-rs`, `vosk`) is a workspace dependency. Adding
  any of these is a new-dependency decision for the owner (AGENTS.md).
- Core configuration lives in `crates/hrdr-agent/src/config/` (`AgentConfig` in
  `mod.rs`, `config_dir()` in `persist.rs` = `hjkl_xdg::config_dir("hrdr")`),
  while frontend display settings live in `crates/hrdr-app/src/config.rs`
  (`UiConfig`/`UiFileConfig`). Shared data is under `hjkl_xdg::data_dir("hrdr")`
  (for example `sessions_dir()`), cache data under `hjkl_xdg::cache_dir("hrdr")`
  (for example `chatgpt_models.json` in
  `crates/hrdr-agent/src/chatgpt_models.rs`). Proposed speech model/cache paths
  should follow these roots.
- The TUI is `crates/hrdr-tui` (with `crates/hrdr-editor` for the editor);
  headless `hrdr run` is in `apps/hrdr/src/headless.rs`; the hub server/PWA are
  `crates/hrdr-agent/src/hub/server/` and the Svelte 5 app in
  `crates/hrdr-agent/web/hub/`.
- The hub wire protocol is v3 (`HUB_PROTOCOL_VERSION`, `HubEvent`, `HubCommand`,
  `HubCapabilities`) and uses serde `deny_unknown_fields`, so adding speech
  capabilities/commands is a protocol change (plan 21 Slice 3 proposes v4; see
  [21 — Full hub ↔ TUI parity](21-hub-tui-parity.md)).
- Config naming follows the repo conventions in AGENTS.md: flat `snake_case`
  keys grouped by family (`tts_*`), unit suffixes (`*_secs`, `*_ms`,
  `*_max_bytes`), positive booleans, `HRDR_*` environment variables, kebab-case
  CLI flags and `DEFAULT_<KEY>` constants. Names below marked **proposed** do
  not exist yet.

## Shared speech architecture (with plan 23)

Plan 22 owns the canonical shared speech-seam specification and Slice 1; plan 23
references the same spec and may port that seam as a prerequisite if STT ships
first. The shared seam is a proposed core module `crates/hrdr-agent/src/speech/`
(a separate `crates/hrdr-speech` crate is an alternative if native dependency or
feature-gating pressure makes it worthwhile; a new workspace member must be
`publish = false` or explicitly decided under the workspace publishing rules).
Proposed types, none implemented yet:

- `SpeechConfig` (loaded in `AgentConfig`, with CLI/env overrides) — the
  canonical proposed key set shared by both plans: `tts_enabled`, `tts_engine`,
  `tts_voice`, `tts_language`, `tts_speed`, `tts_model_dir`,
  `tts_auto_download`, `tts_max_chars`, `stt_enabled`, `stt_engine`,
  `stt_model`, `stt_language`, `stt_model_dir`, `stt_auto_download`,
  `stt_capture_mode`, `stt_silence_ms`, `stt_max_utterance_secs`,
  `stt_vad_enabled`, `stt_submit_after_transcription`, `speech_models_dir`
  (shared model root), with matching proposed CLI flags (`--tts-voice`,
  `--no-tts`, etc.) and `HRDR_TTS_*`/`HRDR_STT_*`/`HRDR_SPEECH_*` environment
  variables after the owner settles naming.
- `SpeechEngine` trait/abstraction (or separate `TtsEngine` and `SttEngine`
  traits sharing a base `Engine` contract) with `capabilities()`, availability
  check, and typed errors (`EngineUnavailable`, `ModelMissing`,
  `LicenseNotAccepted`, `ModelCorrupt`, `DeviceUnavailable`, `Cancelled`,
  `InvalidRequest`). The engine boundary makes synthesis/capture testable with
  deterministic fake backends and lets a backend (sherpa-onnx, ORT, whisper-rs
  later) be swapped without changing TUI/hub/PWA callers.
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
  abstractions and resampling helpers. TTS writes PCM/encoded output through a
  playback sink; STT reads PCM through a capture source. Shared helpers keep
  device/permission failures explicit; no silent fallback that reports success.
  Backends may be linked libraries (`sherpa-onnx`, `ort`, `whisper-rs`, `vosk`,
  `cpal`) or a separately distributed executable behind the same engine contract
  (process isolation, but packaging/licensing/process-lifecycle trade-offs).
  **GPL policy:** no GPL-licensed library is linked or bundled in-process.
  `espeak-ng` is GPLv3 (its `COPYING`), and Piper’s engine is GPL-3.0-or-later
  (its Apache-2.0 wrapper `piper-rs` still brings native Piper/espeak
  licensing); both are avoided by default. If an executable is used at all it
  must be an explicitly separately installed external dependency (never bundled
  or linked) and needs owner approval; for Kokoro G2P prefer
  pure-Rust/`misaki`/English-lexicon approaches, using an out-of-process
  espeak-ng only if multilingual coverage requires it and the owner accepts that
  dependency.
- `SpeechCapabilities` reported by core to every consumer: engine/backend
  availability, configured voice/language/model, whether model is present or
  downloadable, audio output/capture availability, and optional remote-provider
  status. Hub/PWA inheritance uses these capabilities and core commands; the
  audio transport is an open decision. TTS and STT share engine/model/config
  management but ship independently.

**Privacy and failure rules:** local engines and no network use are the default;
audio and transcripts are never sent to a remote service unless an explicit
remote provider is configured; logs/error messages must not contain audio or
sensitive text; missing devices, unsupported platforms, missing models and
unavailable engines fail loudly with a user-visible message/notice, never as a
fake success or panic.

## Slice order

### Slice 1 — Shared speech seam, model manager, config and capability registry (canonical owner)

- Deliver the shared seam above; this plan owns the canonical shared-seam spec
  and Slice 1 (plan 23 references it and may port it as a prerequisite if STT
  ships first rather than duplicating it). Proposed module/bootstrap types and
  proposed config keys are marked as proposals; settle final names per AGENTS.md
  during the slice.
- Add `speech_models_dir`/per-family model paths, validation, model registry
  metadata and license/checksum gate, with no downloads at startup. Add a
  user-facing way to inspect installed/missing models (command/CLI/help text
  decided per UX) and clear errors.
- Capability reporting consumed by core/frontends (and hub later); headless
  error/notice behaviour when speech is unavailable.
- Tests: config round-trip/defaults/validation for proposed `tts_*`/`stt_*`/
  shared keys, env/CLI precedence; missing/corrupt model rejection; checksum
  mismatch refusal; license gate refusal/acceptance; no network/model download
  unless explicitly requested; fake engine availability/capability reporting;
  cross-platform path resolution; unit tests that a disabled/unavailable engine
  returns a clear error and never reports success.

**Done when** the shared seam compiles feature-gated/optional as chosen, config
and model management are validated and tested with no silent downloads, and TTS
and STT can both plug into the same engine/model/capability contract.

### Slice 2 — Kokoro-82M backend and audio playback abstraction

- Implement the proposed local TTS backend using **Kokoro-82M** via the
  Apache-2.0 `sherpa-onnx` Rust crate (Kokoro TTS examples) or ONNX Runtime
  (`ort`, MIT OR Apache-2.0; currently pre-release `2.0.0-rc.15` on crates.io
  with no stable release, so API/pinning stability is a trade-off) if chosen in
  Open decisions. Kokoro-82M weights are Apache-2.0 (`hexgrad/Kokoro-82M`), 82M
  parameters, v1.0 with 8 languages/54 voices. The Python reference
  (`hexgrad/kokoro`) uses `misaki` G2P and optionally `espeak-ng`; **espeak-ng
  is GPLv3** (confirmed from its `COPYING`), so it must not be linked or bundled
  in-process. Prefer a pure-Rust/`misaki`/English-lexicon G2P path for Kokoro;
  multilingual G2P that genuinely needs espeak-ng must run it out-of-process
  only as an explicitly separately installed external dependency (or be an owner
  decision), never vendored/linked, with clear refusal/fallback when it is
  absent. Rust G2P/phonemization packaging and per-language behavior must be
  verified before committing to the backend, and the slice records its findings.
- Avoid Piper (`OHF-Voice/piper1-gpl`) in-process: its engine is
  GPL-3.0-or-later (incompatible with MIT hrdr linking), its per-voice
  `MODEL_CARD` dataset chains (common Lessac-derived voices restrict commercial
  use/redistribution) still apply even if a VITS Piper-format voice is run via
  sherpa-onnx, and `piper-rs` still brings native Piper/espeak licensing. Any
  GPL engine (Piper or espeak-ng) stays out of the default build and is never
  bundled/linked; a separately distributed executable would need explicit owner
  approval. Chatterbox (`resemble-ai/chatterbox`) is MIT but
  heavier/Python-centric and deferred/not selected. Record these decisions in
  code/docs so they are not re-litigated.
- Implement playback output behind an abstraction: proposed `cpal` (Apache-2.0)
  device output with `rodio` (MIT OR Apache-2.0) optionally for decoding/mixing;
  resampling via `rubato` (MIT OR Apache-2.0); WAV/fixture handling via `hound`
  (Apache-2.0) only where useful. Handle no-device, permission/busy-device,
  unsupported format and cancellation errors clearly.
- Tests: fake/fixed TTS backend synthesis end-to-end through the playback
  abstraction (sample format/resampling/queueing), missing model, license gate,
  corrupt model, unavailable audio device, cancellation/stop during playback,
  bounded text length (`tts_max_chars`/truncation or refusal) and no network
  unless allowed. Real hardware playback is manual/CI-gap and must be stated as
  such.

**Done when** Kokoro synthesis works behind the shared seam with verified
G2P/packaging and licensing, playback is testable with a fake backend and fails
loudly on real device errors, no GPL libraries (Piper engine, espeak-ng) are
linked or bundled in-process and no restricted weights are linked, and any
espeak-ng use is either absent or an explicitly separately installed
out-of-process dependency under an owner decision.

### Slice 3 — TUI and headless integration

- Speak supported assistant text on a configurable trigger (assistant reply
  completion and/or user-selected message/command; decide exact trigger/UX in
  Open decisions). Push-to-talk does not apply to TTS; trigger by reply
  completion, selection or command. Do **not** speak every streaming token: wait
  for a complete message/segment, coalesce/queue speech, and define
  interruption/stop (key binding, `Esc`/cancel, new turn, quit) that cancels
  audio promptly.
- Handle code/markdown before speech: skip or summarize fenced code blocks,
  tables, links/URLs and markdown chrome per configured policy, bounded by
  `tts_max_chars`; never speak raw markup unintentionally. Respect vim/input
  focus so speech never steals editor input or interferes with modal keys.
- Surface engine/model/device errors as clear notices/toasts without crashing or
  blocking the turn; expose enable/disable and voice/language selection via core
  commands (TUI-local settings stay immediate).
- Headless `hrdr run` has no interactive UI: TTS must default to off unless
  explicitly enabled via config/CLI, and when enabled must either play through
  the host audio device (reporting a clear unavailable-device/model/engine error
  when it cannot) or, if the owner chooses to scope audio playback out of
  headless, refuse TTS explicitly without claiming success. Never silently
  pretend a headless reply was spoken; define the chosen behavior in Open
  decision 4.
- Tests: TUI e2e with a fake TTS engine for speak-on-completion, skip/stop/
  interrupt (new turn/quit/cancel), streaming deltas produce one completed
  utterance not per-token speech, code/markdown skipping, `tts_max_chars`
  bounds, engine unavailable/model missing notice, and no input loss or
  focus/mode regression; headless tests for default-off, explicit opt-in with a
  fake engine/device, and unavailable-device/refused behavior. Manual audio
  check remains a documented platform gap.

**Done when** the TUI and headless `hrdr run` can enable/disable and use TTS
through core only (or headless explicitly refuses it per the chosen scope),
interrupt/stop and markdown/code policies work, and all failures are reported
without blocking input or claiming success.

### Slice 4 — Hub/PWA inheritance

- Advertise TTS availability/configuration through the shared capabilities
  (protocol v4 from plan 21 Slice 3 or an equivalent negotiated extension; hub
  v3 `deny_unknown_fields` means v4 is required for new wire fields). The hub
  inherits TTS from core **by design** — no separate hub speech engine.
- Expose remote toggle and voice/language/stop controls through core commands
  and hub command routes, respecting plan 21 Slice 13 authorization and
  confirmation policy. PWA UI shows speech capability/state and errors; decide
  and implement playback location (browser Web Audio playback of audio sent by
  the hub vs hub-host playback vs both) and codec/streaming transport in the
  open decision, with size/ordering/cancellation bounds.
- Tests: core capability -> hub API/SSE propagation; PWA controls under
  auth/confirmation and offline/unknown-session behavior; fake engine through
  hub/PWA path; audio transport encoding/decoding/order/cancel/limits (fake
  transport in Node/Rust tests); browser/host audio privacy and no-network
  defaults; no hub-only implementation tests (engine lives in core). Browser
  playback relies on the browser E2E decision (plan 21 Open decision 9).

**Done when** a remote PWA can see and use core TTS capabilities under the
chosen transport, with bounds and tests, and the engine remains core-owned.

### Slice 5 — Verification, docs, cross-platform and closeout

- Verify Linux/macOS/Windows behaviour for engine build/static linking, audio
  device discovery, unavailable-device/permission-denied paths and model cache
  paths; report which platforms were actually run versus CI-only. Document
  native-library download/static-linking validation in CI (especially
  `sherpa-onnx` / ONNX Runtime first-build requirements).
- Update README/config docs, `CHANGELOG.md`, and close open decisions with
  options recorded before landing; clean temporary/build output. Follow the repo
  plan-closeout convention: update `docs/plan/00-index.md`, move any leftover
  gaps to the backlog (`docs/backlog/`), and delete this phase file
  (`docs/plan/22-text-to-speech.md`) once shipped.
- Tests: full speech seam + TUI + hub/PWA integration on fake engines; real
  audio smoke is manually verified or explicitly listed as an unrun gap; no
  secrets/audio in logs; model license/checksum gate covered end to end.

**Done when** TTS ships through the shared core seam with tested failure paths,
documented cross-platform coverage/gaps, and no hub-only implementation.

## Open decisions

1. **TTS backend and G2P packaging.** Options: `sherpa-onnx` Rust crate
   (Apache-2.0, Kokoro examples, portable native libs) vs ONNX Runtime `ort`
   (MIT OR Apache-2.0, more manual model pipeline; currently pre-release
   `2.0.0-rc.15` with no stable release, so weigh API instability/pinning and
   upgrade risk) vs invoking an external executable (process isolation but
   packaging/licensing/process-lifecycle complexity; GPL executables such as
   Piper or espeak-ng are not bundled or linked in-process and need explicit
   owner approval as separately installed external dependencies). Decide G2P:
   prefer pure-Rust/`misaki`/English-lexicon G2P for Kokoro; `espeak-ng` is
   **GPLv3** (its `COPYING`), so if multilingual G2P needs it, run it only
   out-of-process as an explicitly separately installed external dependency (or
   make multilingual support an owner decision) — never link/bundle it. Decide
   per-language behavior/support and whether non-English voices ship now.
   Trade-off: native-build complexity, bundle size and license constraints vs
   multilingual coverage.
2. **Local-only vs optional remote TTS provider.** Default is local-only and
   network-free. A remote provider would need explicit opt-in, credential
   handling, privacy disclosure, cost/rate limits and provider error handling;
   decide whether to support it at all or defer until there is a concrete
   provider.
3. **Model download/cache/size/license policy.** Decide default model root (data
   dir vs cache dir), explicit download command/flags, `auto_download` default,
   checksum/source pinning, size budget, cleanup/retention and consent flow for
   accepted licenses; no silent downloads.
4. **TUI and headless playback UX and triggers.** Decide speak-on-completion vs
   key/command selection, default on/off, voice/language/speed controls,
   stop/interrupt binding, queueing across turns, code/markdown/URL handling
   policy, and whether headless `hrdr run` supports host audio playback when
   explicitly enabled or refuses TTS explicitly (default off).
5. **Hub/PWA audio transport and playback location.** Browser Web Audio playback
   (hub sends encoded audio/PCM chunks under limits) vs hub-host playback (PWA
   only controls it) vs both; choose codec/sample rate/bandwidth, streaming vs
   whole-utterance delivery, cancellation, backpressure and privacy. This
   depends on plan 21 protocol v4/Open decision 8 and the browser E2E decision
   (plan 21 Open decision 9).
6. **Config/CLI naming confirmation.** The proposed `tts_*`/`stt_*`/`speech_*`
   keys above (the canonical `SpeechConfig` set in Shared speech architecture,
   including `stt_max_utterance_secs`, `stt_vad_enabled` and
   `stt_submit_after_transcription`), env vars and CLI flags need owner
   approval/final names per AGENTS.md before implementation; plan 23 uses the
   same key set.
7. **Feature gating and crate boundary.** Feature-gate native engines in
   `hrdr-agent` vs a new `hrdr-speech` crate (`publish = false` or explicit
   publishing choice), and whether engines are optional at build time so a
   default build has no native audio dependencies. Trade-off: build simplicity
   vs default dependency footprint.

## Considered and deferred

- **Piper** (GPL-3.0-or-later engine and restricted voice dataset chains) and
  **espeak-ng** (GPLv3) are not linked, bundled or vendored in-process; Piper’s
  voice models are not adopted unless licensing is separately resolved, and any
  external GPL executable is out of scope without explicit owner approval as a
  separately installed dependency. **Chatterbox** is MIT but
  heavier/Python-centric and not selected.
- **Server/PWA-only TTS implementations** are explicitly out of scope: all
  speech lives in hrdr’s core speech subsystem so headless/TUI/hub/PWA share one
  engine/model/config path.
- **Remote TTS provider integration** is deferred pending an open decision and a
  concrete provider; the local-first path is the baseline.
