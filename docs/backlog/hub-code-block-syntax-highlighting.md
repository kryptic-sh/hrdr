# Hub code blocks have no syntax highlighting

2027-01-01

The hub PWA renders assistant markdown with `marked` + `DOMPurify`
(`crates/hrdr-agent/web/hub/src/lib/markdown.js`, `MARKDOWN_ALLOWED_TAGS`), so a
fenced code block comes out as plain monospace text. The TUI already highlights
code blocks (`syntect`, workspace dependency used by `hrdr-app`).

## Decision (owner, 2027-01-01)

**A wasm build of the TUI's highlighting, shared through the transcript-core
seam** — not a second JS highlighter. One grammar set and one implementation, so
the TUI and the hub cannot drift: highlight through the agnostic shared seam
(`crates/hrdr-transcript`, built to `hrdr-transcript-wasm`) that both consume.

## What it would take

- Move the highlight entry point (grammar by info string, theme → styled spans)
  into the agnostic shared core and expose it through `hrdr-transcript-wasm`;
  the TUI's `hrdr-app` path calls the shared code, not a copy of it, and the PWA
  calls the wasm export. No web-specific or TUI-specific types in the seam.
- Highlight a fenced block's body by its info string in the hub's markdown
  renderer, and keep the result inside the sanitizer's allowed tags/attributes
  (or as markup the sanitizer allows, never as raw HTML from the model).
- A theme that works with the hub's light and dark styles, and no layout shift
  while a streamed block grows.
- Tests for the shared highlighting live with the shared code (grammar per info
  string, unknown language falls back to plain, theme mapping); the PWA test
  covers the render wiring; the hub `npm test` build-freshness gate covers the
  committed wasm output.
