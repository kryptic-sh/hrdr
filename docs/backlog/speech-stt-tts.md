# Speech: speech-to-text and text-to-speech

Raised 2026-12-20; parked at the user's request pending discussion. No code or
dependencies added.

**Open:** whether to build speech at all, and the open product calls: local-only
vs optional remote providers; TTS backend and G2P packaging (including GPL
`espeak-ng` policy); STT backend, model and language set; model
download/cache/size/license policy (per-model weights terms); TUI
playback/capture triggers and key bindings; hub/PWA audio transport;
privacy/permissions/offline behavior; config/CLI naming; feature gating and
crate boundary. The licensing research, engine options and declined choices are
in [speech.md](../speech.md).

**What it takes:** owner discussion, then implementation through the shared core
speech subsystem so the hub inherits it by design; TTS and STT share
engine/model management and are separately implementable (shared config keys,
engine/model manager, capability reporting and model/license gate; TTS and STT
are separate backends/pipelines).

**Options:** decline or park speech; build STT only, TTS only, or both;
local-only or optional remote providers. Concrete backend options and their
licensing trade-offs are in [speech.md](../speech.md#text-to-speech-research)
and [speech.md](../speech.md#speech-to-text-research).

**Recommendation (not an answer):** keep speech parked until the licensing and
engine calls are settled — no speech code or dependency exists.

**Evidence:** [speech.md](../speech.md) (design and licensing research); no
speech code or audio/speech dependencies in the workspace.
