// The hub's `grep`, `find`, `ls` and `tree` cards.
//
// Each result is the tool's own rendered text: `grep` matches as
// `path:line:text` (context rows `path-line-text`, `--` between groups, and
// `(no matches)` when nothing matched), `find` one relative path per line,
// `ls` one entry per line with a trailing separator on a directory, `tree` an
// indented `├──`/`└──` listing under its root. The renderers turn that back
// into rows the card can draw.

import { argString, parseArgs, pathLabel, splitLines } from "./args.js";

// Lazy, so the leftmost `:<line>:` wins: a match whose text itself holds
// `01:02:03` stays one row, and a colon in a path (`C:\dir\a.rs`, or one not
// followed by digits) stays part of the path. A path that itself holds
// `:<digits>:` is the one shape this cannot tell apart from the split.
const GREP_MATCH_RE = /^(.*?):(\d+):(.*)$/;
const GREP_CONTEXT_RE = /^(.*?)-(\d+)-(.*)$/;
const NOTE_PREFIX = "… [";
// What a search tool reports when nothing matched (`NO_MATCHES` in
// crates/hrdr-tools/src/tools/mod.rs) — an empty result, not a found path.
const NO_MATCHES = "(no matches)";
// `grep -C` puts this between disjoint context groups.
const CONTEXT_SEPARATOR = "--";

/** The search-card detail: pattern, scope chips and matches grouped by file. */
export function grepView(item) {
  const name = item?.name === "find" ? "find" : "grep";
  const parsed = parseArgs(item?.args) ?? {};
  const result = typeof item?.result === "string" ? item.result : "";
  const groups = [];
  const notes = [];
  let total = 0;
  for (const line of splitLines(result)) {
    if (line.startsWith(NOTE_PREFIX)) {
      notes.push(line);
      continue;
    }
    if (line.trim() === NO_MATCHES || line.trim() === CONTEXT_SEPARATOR) {
      continue;
    }
    const match = GREP_MATCH_RE.exec(line);
    const context = match ? null : GREP_CONTEXT_RE.exec(line);
    if (match) {
      const group = groupFor(groups, match[1]);
      group.rows.push({ line: Number(match[2]), text: match[3], kind: "match" });
      group.count += 1;
      total += 1;
      continue;
    }
    if (context) {
      const group = groupFor(groups, context[1]);
      group.rows.push({
        line: Number(context[2]),
        text: context[3],
        kind: "context",
      });
      continue;
    }
    notes.push(line);
  }
  const paths = name === "find" ? findPaths(result) : [];
  return {
    kind: name,
    pattern: argString(parsed, "pattern") || argString(parsed, "title"),
    scope: pathLabel(parsed, name, ""),
    glob: argString(parsed, "glob"),
    groups: name === "find" ? [] : groups,
    paths,
    total,
    count: name === "find" ? paths.length : total,
    notes,
  };
}

// `find`'s hits, one relative path per line.
function findPaths(result) {
  return splitLines(result).filter((line) => {
    const text = line.trim();
    return (
      text !== "" &&
      text !== NO_MATCHES &&
      !line.startsWith(NOTE_PREFIX)
    );
  });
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
