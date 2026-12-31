# Hub attachments: upload images and documents from the PWA

Raised 2026-01-01 by the owner ("another thing we need planned is to add
attachment support for the hub").

**Open:** the hub PWA cannot attach images or documents to a prompt. The hub
parity plan keeps this as [hub-tui-parity](../plan/hub-tui-parity.md) Slice 15
(decisions 5: bounded uploads through the attachment store, no reading files on
the hub's machine), and the TUI's attachment path is defined in
[images](../plan/images.md). This item tracks making that slice concrete and
implementing it.

Scope to plan and deliver:

- **Hub wire/API:** authenticated, bounded attachment upload from the PWA into
  the existing content-addressed attachment store; metadata on the prompt
  record; delivery to the model via the session seam/host under the same media
  type, size and modality checks as the TUI; protocol bump if the current v5
  wire needs new fields. Never accept hub-machine paths or raw bytes inside
  transcript JSON/SSE.
- **PWA mobile/web UX:** file picker, camera capture where supported, clipboard
  image paste, upload progress/cancel/retry, preview chips with remove before
  send, clear upload and offline/error states, and touch-friendly layout inside
  the composer.
- **Rendering/history:** attachment labels/thumbnails/download links in live and
  historical transcripts (read-only in history), matching TUI information;
  bounded sizes, safe MIME sniffing/sanitization, no unsafe inline HTML.
- **Lifecycle/security:** limits (count, bytes, media types), owner-only store
  permissions, cleanup/orphan retention, upload auth failures, cap enforcement,
  and tests covering auth, limits, resume/restore, and no hub-machine path
  acceptance.
- **Planning:** expand Slice 15 with the wire/API and PWA UX split (likely
  separate hub/API and PWA slices) once the plan consolidation lands.

**Evidence:** `docs/plan/hub-tui-parity.md` Slice 15, `docs/plan/images.md`,
`crates/hrdr-agent/src/attachment_store`,
`crates/hrdr-agent/web/hub/src/App.svelte`.
