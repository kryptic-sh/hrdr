// The hub's `read` and `write` cards.
//
// A `read` result is line-numbered (`   12: text`, `read.rs`): the renderer
// turns it back into numbered rows so the card can draw a gutter. A `write`
// call is its contents, from the args, highlighted by the path's extension
// (`ToolBody::Code` in crates/hrdr-agent/src/transcript.rs).

import { argString, langForPath, pathLabel, parseArgs, splitLines } from "./args.js";

const NUMBERED_RE = /^\s*(\d+): ?(.*)$/;
const READ_NOTE_RE = /^… \[showing lines (\d+)–(\d+) of (\d+)/;

/**
 * A read result as numbered rows: `{ rows, first, last, total, note }`, where
 * each row is `{ no, text }`. A result with no numbered line at all (an error
 * or a plain body) comes back as `rows: null` with the raw text in `text`.
 */
export function readView(item) {
  const parsed = parseArgs(item?.args) ?? {};
  const path = pathLabel(parsed, "read", "?");
  const result = typeof item?.result === "string" ? item.result : "";
  const rows = [];
  const text = [];
  let note = "";
  for (const line of splitLines(result)) {
    const numbered = NUMBERED_RE.exec(line);
    if (numbered) {
      rows.push({ no: Number(numbered[1]), text: numbered[2] });
      continue;
    }
    const tail = READ_NOTE_RE.exec(line);
    if (tail) {
      note = line.replace(/^… \[/, "").replace(/\]$/, "");
      continue;
    }
    text.push(line);
  }
  const range = rangeChip(rows);
  return {
    path,
    lang: langForPath(path),
    rows: rows.length > 0 ? rows : null,
    text: text.join("\n"),
    range,
    note,
    lineCount: rows.length,
  };
}

/** `L120–168` for the numbered rows read, or `""` when there are none. */
export function rangeChip(rows) {
  if (!rows || rows.length === 0) {
    return "";
  }
  const first = rows[0].no;
  const last = rows[rows.length - 1].no;
  return first === last ? "L" + String(first) : "L" + String(first) + "–L" + String(last);
}

/**
 * A `write` call: the contents from the args, the path and the badge its
 * result states (`Created <path> (N lines)` — `write` refuses to overwrite, so
 * a created file is the only success it reports).
 */
export function writeView(item) {
  const parsed = parseArgs(item?.args) ?? {};
  const path = pathLabel(parsed, "write", "?");
  const content = argString(parsed, "content");
  const result = typeof item?.result === "string" ? item.result : "";
  const lines = splitLines(content);
  return {
    path,
    lang: langForPath(path),
    content,
    lines,
    lineCount: lines.length,
    badge: /^Created /.test(result.trim()) ? "created" : "",
    result: result.trim(),
  };
}
