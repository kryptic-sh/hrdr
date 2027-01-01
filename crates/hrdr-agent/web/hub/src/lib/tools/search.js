// The hub's `grep`, `find`, `ls` and `tree` cards.
//
// Each result is the tool's own rendered text: `grep` matches as
// `path:line:text` (context rows `path-line-text`, `--` between groups),
// `find` one relative path per line, `ls` one entry per line with a trailing
// separator on a directory, `tree` an indented `├──`/`└──` listing under its
// root. The renderers turn that back into rows the card can draw.

import { argString, parseArgs, pathLabel, splitLines } from "./args.js";

const GREP_MATCH_RE = /^(.*):(\d+):(.*)$/;
const GREP_CONTEXT_RE = /^(.*)-(\d+)-(.*)$/;
const NOTE_PREFIX = "… [";

/** The search-card detail: pattern, scope chips and matches grouped by file. */
export function grepView(item) {
  const name = item?.name === "find" ? "find" : "grep";
  const parsed = parseArgs(item?.args) ?? {};
  const result = typeof item?.result === "string" ? item.result : "";
  const groups = [];
  const notes = [];
  let total = 0;
  let open = null;
  for (const line of splitLines(result)) {
    if (line.startsWith(NOTE_PREFIX)) {
      notes.push(line);
      open = null;
      continue;
    }
    const match = GREP_MATCH_RE.exec(line);
    const context = match ? null : GREP_CONTEXT_RE.exec(line);
    if (match) {
      open = groupFor(groups, match[1]);
      open.rows.push({ line: Number(match[2]), text: match[3], kind: "match" });
      open.count += 1;
      total += 1;
      continue;
    }
    if (context) {
      open = groupFor(groups, context[1]);
      open.rows.push({ line: Number(context[2]), text: context[3], kind: "context" });
      continue;
    }
    notes.push(line);
  }
  return {
    kind: name,
    pattern: argString(parsed, "pattern") || argString(parsed, "title"),
    scope: pathLabel(parsed, name, ""),
    glob: argString(parsed, "glob"),
    groups: name === "find" ? [] : groups,
    paths: name === "find" ? findPaths(result) : [],
    total,
    count: name === "find" ? findPaths(result).length : total,
    notes,
  };
}

// `find`'s hits, one relative path per line.
function findPaths(result) {
  return splitLines(result).filter(
    (line) => line.trim() && !line.startsWith(NOTE_PREFIX),
  );
}

function groupFor(groups, path) {
  const last = groups[groups.length - 1];
  if (last && last.path === path) {
    return last;
  }
  const group = { path, rows: [], count: 0 };
  groups.push(group);
  return group;
}

/** The directory-card detail for `ls` and `tree`. */
export function dirView(item) {
  const name = item?.name === "tree" ? "tree" : "ls";
  const parsed = parseArgs(item?.args) ?? {};
  const result = typeof item?.result === "string" ? item.result : "";
  const lines = splitLines(result);
  if (name === "tree") {
    const rows = treeRows(lines.slice(1));
    return {
      kind: "tree",
      path: pathLabel(parsed, name, "."),
      root: lines.length > 0 ? lines[0].trim() : pathLabel(parsed, name, "."),
      rows,
      entries: rows.filter((row) => row.kind !== "note").length,
      dirs: rows.filter((row) => row.kind === "dir").length,
    };
  }
  const rows = lines.map((line) => lsEntry(line));
  return {
    kind: "ls",
    path: pathLabel(parsed, name, "."),
    root: "",
    rows,
    entries: rows.length,
    dirs: rows.filter((row) => row.kind === "dir").length,
  };
}

// One `ls` entry: a directory carries the tool's trailing separator.
function lsEntry(line) {
  const text = line.trim();
  const isDir = text.endsWith("/") || text.endsWith("\\");
  return {
    depth: 0,
    name: text,
    kind: isDir ? "dir" : "file",
  };
}

// One `tree` row: its indent depth, its branch glyph and what it names.
function treeRows(lines) {
  const rows = [];
  for (const line of lines) {
    if (!line.trim()) {
      continue;
    }
    if (line.trim().startsWith(NOTE_PREFIX)) {
      rows.push({ depth: 0, name: line.trim(), kind: "note" });
      continue;
    }
    const branch = /^((?:│   |    )*)(?:├── |└── )?(.*)$/.exec(line);
    const indent = branch ? branch[1].length : 0;
    const name = branch ? branch[2] : line;
    const kind = name.endsWith("/") || name.endsWith("\\")
      ? "dir"
      : name.endsWith("@")
        ? "link"
        : "file";
    rows.push({ depth: indent / 4, name, kind });
  }
  return rows;
}
