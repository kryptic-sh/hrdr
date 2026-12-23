# 18 — Image and document input

Status: **planned** (not started; no slices implemented).

Support images and documents (the media types hrdr already sends: PNG, JPEG,
GIF, WebP, PDF) in two places where the model currently cannot receive them:
pasting a file path into the composer should turn it into an `@path` mention
that attaches on send, and the `read` tool should return images/documents as
provider-parseable attachments rather than failing as non-text files.

## Goal

Make the common workflow work end to end: a user pastes the path to a screenshot
or PDF (or the model calls `read` on one) and the model actually receives the
bytes as an image/PDF attachment the provider can parse, with the existing
modality, size, sandbox and persistence rules respected. Default behaviour stays
local; no base64 text is dumped into history or session JSON.

## What exists today (verified 2026-12-18)

- **Media types and gates:** `hrdr_llm::media::{MediaType, Attachment}` sniffs
  PNG/JPEG/GIF/WebP/PDF by magic bytes; `media::check_attachments` and
  `Client::check_attachments` enforce role placement, model input modalities
  (`input_modalities_cached`), the per-attachment ceiling
  (`max_attachment_bytes`), and the provider/dialect rules. Attachments render
  for OpenAI-compatible content parts, native Anthropic `image`/`document`
  blocks, and OpenRouter PDF plugins.
- **User-message mention path:**
  `hrdr_tools::{read_attach_media, read_attach_file, read_attach_dir}` resolve
  paths under the sandbox rules; `hrdr_app::util::expand_mentions_tracked` /
  `prepare_outgoing_tracked` turn `@image.png` / `@doc.pdf` mentions into
  `Outgoing.attachments`, inline text files and directory listings into the sent
  message, and return the paths to mark as read.
  `Steer::with_labelled_attachments` labels attachments in the model-facing text
  while keeping the user's typed display copy.
- **Clipboard paths:** `hrdr_app::clipboard_paste` inspects the clipboard image
  bytes, then a copied file URI (`text/uri-list`) through `read_attach_media`;
  `App::paste_clipboard` (Ctrl+]) turns media into `App::pending_attachments`
  and only routes non-media text through `App::on_paste`. `/paste` inserts
  `@<path> ` when the clipboard text is a single-line existing file path, else
  inserts the text. `App::on_paste` deliberately keeps a pasted path as plain
  text (its doc comment explains this was to avoid guessing at drag/paste
  intent).
- **Attachment storage:** `hrdr_agent::attachment_store` keeps session
  attachment bytes content-addressed beside the session (`AttachmentRef`,
  `MessageAttachments`) and session load reports missing/corrupt references as
  `AttachmentLoss`; `ChatMessage.attachments` is the wire/history carrier.
- **Read tool and tool results:** `ReadTool` in
  `crates/hrdr-tools/src/tools/read.rs` reads text with line ranges and rejects
  invalid UTF-8 as "not a text file". `Tool::execute` returns `Result<String>`;
  the turn loop stores a `ChatMessage::tool_result` with that text.
  `ChatMessage.attachments` is documented as user-turn attachments, and
  `media::check_attachments` currently rejects any attachment on a non-user
  message.

## Slice 1 — pasted file paths become `@path` mentions

- Add a shared helper in `hrdr-app` (used by the TUI and any headless input
  path) that recognises a pasted value that is exactly one file/directory path:
  trim surrounding whitespace and matching quotes, accept `file://` URIs and
  `~`/relative/absolute paths, resolve under the current cwd (same resolution
  and security checks as `@` mention expansion), and require it to exist. Then
  insert `@<path> ` (one mention, trailing space) instead of the raw path; if
  the input already starts with `@` leave it alone. Multi-line pastes and text
  containing a path inside prose stay plain text.
- Call it from `App::on_paste` after the login-modal guard (never rewrite a
  pasted API key) and before `editor.paste`; reuse it from `/paste` so the
  existing single-path behavior and terminal paste agree. Update the `on_paste`
  doc comment (its deliberate "path stays text" decision is what this slice
  changes) and keep `Ctrl+]` / clipboard image-byte paste working as today.
- On send, `prepare_outgoing_tracked` already turns the resulting `@path` into
  an attachment for images/PDFs, inlines text files/directories, and marks the
  inlined paths read — so no send-path fork is needed. Test that the mention
  survives editing/display (`Steer.display` still shows what the user pasted)
  and that an image path pasted this way reaches `Outgoing.attachments`.
- Tests: relative/absolute/quoted/file-URI paths; nonexistent path and plain
  prose/path-like snippets remain text; multi-line paste unchanged; login modal
  receives the raw key; text file inlined and image/PDF attached on send;
  directory mention produces a listing; pasting an already-`@` path does not
  double it.

## Slice 2 — `read` returns images/documents as provider attachments

- `ReadTool` first checks the file's bytes with `hrdr_tools::read_attach_media`
  / `MediaType::sniff`. For an image or PDF it returns a short textual header
  plus an attachment (name, media type, bytes) instead of the invalid-UTF-8
  error; non-media binary files keep the existing "not a text file" error, and
  text files/directories keep today's line-range behavior.
- Extend the tool-result path to carry attachments: add a tool result shape
  carrying text + `Vec<Attachment>` (or an equivalent outbox on `ToolContext`),
  store the attachments on the tool-result message, and update
  `media::check_attachments` to allow attachments on tool-result messages while
  keeping the rule for assistant turns. The modality and size gates must run per
  model as for user attachments; if the model cannot accept the media type,
  fail/return a clear notice rather than sending it.
- **Provider serialization, per dialect:**
  - Anthropic native: render image/document blocks inside the tool-result
    content rather than as a user message.
  - OpenAI-compatible chat completions: use content parts on the tool message
    where the provider accepts them; where a provider rejects media in tool
    results, deliver the attachment as a following user-role message labelled as
    the read attachment (same labelled form as
    `Steer::with_labelled_attachments`) instead of silently dropping it. Verify
    the chosen wire shape against the existing `graft_attachments` tests and a
    mock server.
  - Responses/Codex: map to its `input_image`/`input_file` tool-output form or
    the same following-message fallback; keep the dialect rule in one place
    (modelled on `backend`/`is_openrouter` helpers in `client/backend.rs`).
- Session/transcript: persist tool-result attachments through the existing
  content-addressed `attachment_store` (extend `MessageAttachments` indexing to
  tool messages), restore them on resume with the same `AttachmentLoss`
  handling, and keep binary bytes out of session JSON/transcript text. The
  displayed tool result can name the attached file; `/export` and copy remain
  text.
- Tests: `ReadTool` on PNG/PDF returns attachment + header; invalid UTF-8
  non-media still errors; model input-modality refusal (e.g. text-only model);
  size-ceiling refusal; provider wire snapshots for Anthropic, OpenAI-compatible
  and Codex/Responses (attachment-in-tool-result and the fallback); session
  round-trip/resume and corrupt-blob loss reporting; mock-server test where a
  `read` call's image reaches the provider request as an image block; sub-agent
  delegation still gates attachments by the sub-agent model's modalities.

## Slice 3 — follow-ups and open questions

- If pasted files should include formats beyond the current media types (DOCX,
  XLSX, etc.), that needs a new extractor/renderer and provider mapping; out of
  scope until asked.
- **Image generation/editing:** the phrase "image creating" was also raised on
  2026-12-18. If that means having hrdr generate or edit images (not input/read
  of existing files), it is a separate phase: decide the tool/command surface
  (`create_image` tool or `/image`), provider API/dialect support, where output
  files are written, and how generated images are displayed/attached. Not part
  of this plan.
- Decide whether directory mentions (`@screenshots/`) should attach leaf images
  or stay a one-level listing (today it is a listing, deliberately not a dump of
  fifty images).

## Traps

- Never put base64 bytes into message text, transcript entries, history, or
  session JSON; attachments ride in `Attachment`/`attachment_store` only.
- Do not break `media::check_attachments`'s rejection of assistant-turn
  attachments, and do not weaken modality/size gates for tool results.
- Pasting a path must not trigger file reads or attachment creation at paste
  time (only on send), and must keep the login key field verbatim; a pasted
  prose snippet that happens to contain a path stays text.
- Resolve paths through the existing sandbox/secret checks, not raw `Path::new`
  joins; keep Windows path quoting/`file://` handling general.
- Keep the provider dialect decision in `hrdr-llm` (one seam) so every provider
  gets the same attachment shape; do not hand-roll a second content-part builder
  in a backend.
