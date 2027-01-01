// Highlighted rows for the hub's file cards (`read`, `write`) from the shared
// highlighter, one row of coloured spans per line.
//
// The highlighter's answer is checked against the text it was given, the way
// the Markdown renderer checks its own (`highlightSpans` in markdown.js): a
// short or reshaped answer must not cost the card its content, so anything that
// does not spell the code back in full renders plain.

import { highlightBlock } from "../highlight.js";

const COLOR_RE = /^#[0-9a-f]{6}$/i;

/**
 * `lines` as rows of `{ color, text }` spans for `lang`, or `null` when the
 * block cannot be highlighted (no language, no highlighter, no grammar, or an
 * answer that does not spell the lines back).
 */
export function highlightedLines(lang, lines) {
  if (!lang || lines.length === 0) {
    return null;
  }
  const body = lines.join("\n") + "\n";
  const block = highlightBlock(lang, body);
  if (block === null || block.plain) {
    return null;
  }
  const rows = [];
  let text = "";
  for (const row of block.rows) {
    const spans = [];
    for (const span of row) {
      const fg = String(span?.fg ?? "");
      if (!COLOR_RE.test(fg)) {
        return null;
      }
      const piece = String(span?.text ?? "");
      text += piece;
      spans.push({ color: fg.slice(1).toLowerCase(), text: piece });
    }
    rows.push(spans);
  }
  return text === body && rows.length === lines.length ? rows : null;
}
