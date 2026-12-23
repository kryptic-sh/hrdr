# Image and document input: pasted file paths become `@path` mentions and `read` supports media

Raised 2026-12-18.

**Open:** [plan 18](../plan/18-images.md) (not started) lists the verified gaps:
`App::on_paste` keeps a pasted path as text; `read` rejects non-UTF-8;
`check_attachments` limits attachments to user messages. Slice 1: a pasted
single file path becomes an `@path` mention that attaches on send; Slice 2:
`read` returns images/PDF as attachments with provider dialect mapping,
modality/size gates, and tool-result attachment storage/restore. Respect
existing modality, size, sandbox and persistence rules (no base64 in
history/session JSON).

**What it takes:** the two plan 18 slices and tests. Hub parity follows in the
same change once hrdr file attachments land: plan 21 Slice 15 must also support
hub/PWA image and document attachments end-to-end — file picker/drag/paste,
bounded authenticated upload through the content-addressed store, provider
modality/size gates, transcript and history rendering, storage cleanup and tests
— not a text-only hub. Keep arbitrary hub-machine paths private; plan 21 open
decision 6, restated as item 5 in
[hub-parity-open-decisions](hub-parity-open-decisions.md).
