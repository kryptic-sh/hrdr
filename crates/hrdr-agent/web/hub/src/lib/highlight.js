// Code-block syntax highlighting through the shared transcript core.
//
// The hub colours fenced code with the same Rust highlighter the TUI uses:
// `hrdr-transcript`'s `highlight_code`, exported by `wasm/transcript_core.js`.
// An adapter that loads the WASM module installs the export with
// `setCodeHighlighter`; until one is installed (or if it refuses), the Markdown
// renderer emits plain text — the markup it emitted before highlighting.

/** The theme the hub colours code with: its styles are dark. */
export const HIGHLIGHT_THEME = "dark";

let highlighter = null;
let reportedFailure = false;
let generation = 0;
const changeListeners = new Set();

/**
 * Install the shared highlighter: `highlight_code(lang, code, theme)`, which
 * returns the rows of styled spans as JSON. Anything else uninstalls it, and
 * every listener subscribed with `onCodeHighlighterChange` then runs so a view
 * that already rendered plain blocks can recolour them.
 */
export function setCodeHighlighter(fn) {
  highlighter = typeof fn === "function" ? fn : null;
  reportedFailure = false;
  generation += 1;
  for (const listener of Array.from(changeListeners)) {
    listener();
  }
}

/**
 * Run `listener` whenever the installed highlighter changes; returns the
 * unsubscribe function.
 */
export function onCodeHighlighterChange(listener) {
  changeListeners.add(listener);
  return () => changeListeners.delete(listener);
}

/**
 * A counter that changes every time `setCodeHighlighter` runs, so a view can
 * tell whether the highlighter it rendered with is still the installed one.
 */
export function codeHighlighterGeneration() {
  return generation;
}

/** Whether a shared highlighter is installed. */
export function hasCodeHighlighter() {
  return highlighter !== null;
}

/**
 * The highlighted form of one code block from the shared highlighter:
 * `{ rows, plain }`, where `plain` means no grammar claimed the block (the
 * caller renders it as plain text), or `null` when nothing could be highlighted
 * (no highlighter installed, or the call failed).
 */
export function highlightBlock(lang, code, theme = HIGHLIGHT_THEME) {
  if (highlighter === null || code === "") {
    return null;
  }
  try {
    const parsed = JSON.parse(highlighter(lang, code, theme));
    if (!parsed || !Array.isArray(parsed.lines)) {
      return null;
    }
    return { rows: parsed.lines, plain: parsed.plain === true };
  } catch (err) {
    // A failing highlighter must not take the transcript down: the block
    // renders plain, and the first failure is reported once rather than on
    // every streamed reparse of the same block.
    if (!reportedFailure) {
      reportedFailure = true;
      console.warn("hrdr hub: code highlighting failed, rendering plain", err);
    }
    return null;
  }
}
