# Hub code blocks have no syntax highlighting

2027-01-01

The hub PWA renders assistant markdown with `marked` + `DOMPurify`
(`crates/hrdr-agent/web/hub/src/lib/markdown.js`, `MARKDOWN_ALLOWED_TAGS`), so a
fenced code block comes out as plain monospace text. The TUI already highlights
code blocks (`syntect`, workspace dependency used by `hrdr-app`).

## What it would take

- Highlight a fenced block's body by its info string in the hub's markdown
  renderer, and keep the result inside the sanitizer's allowed tags/attributes
  (or keep highlighting as markup the sanitizer allows, never as raw HTML from
  the model).
- A theme that works with the hub's light and dark styles, no layout shift while
  a streamed block grows.
- The highlighting has to run in the browser (WASM or a JS highlighter); pick
  what fits the PWA's bundle and its committed `package-lock.json`.

## Options

- A WASM build of the shared highlighting the TUI uses (one grammar set, but the
  `hrdr-transcript-wasm` seam has to carry it).
- A JS highlighter bundled with the PWA (smaller seam, second grammar set).
