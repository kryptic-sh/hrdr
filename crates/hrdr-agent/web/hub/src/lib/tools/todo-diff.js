// The `todo_list` / `todo_create` / `todo_update` list diff.
//
// Every todo result echoes the whole list (`render_todos` in
// crates/hrdr-tools/src/tools/todo.rs): one `#id <mark> <content>` line per
// item, an indented `↳ evidence` line under a completed one, and a
// `(waits on #N)` suffix on a linked one. The call's args say what it asked
// for, so the two together read as a compact diff of the list.

import { parseArgs, splitLines } from "./args.js";

const STATUS_MARKS = {
  "✓": "completed",
  "✗": "cancelled",
  "⠋": "in_progress",
  " ": "pending",
};

/**
 * The list a todo result echoed: `{ prefix, notes, items }`, where `prefix` is
 * the tool's own first line (`Created #4.`), `notes` are the tool's advisory
 * lines and each item carries its id, status, content, evidence and link.
 */
export function parseTodoResult(text) {
  const lines = splitLines(text);
  const items = [];
  const notes = [];
  let prefix = "";
  let current = null;
  for (const line of lines) {
    const item = /^#(\d+) (.) ?(.*)$/.exec(line);
    if (item) {
      const status = STATUS_MARKS[item[2]] ?? "pending";
      const { content, waitsOn } = splitWaitsOn(item[3]);
      current = {
        id: Number(item[1]),
        status,
        content: content.trim(),
        evidence: "",
        waitsOn,
      };
      items.push(current);
      continue;
    }
    const evidence = /^\s+↳ (.*)$/.exec(line);
    if (evidence && current) {
      current.evidence = evidence[1];
      continue;
    }
    if (line.trim() === "(no todos)") {
      prefix = line.trim();
      current = null;
      continue;
    }
    if (!prefix && line.trim()) {
      prefix = line.trim();
      continue;
    }
    if (line.trim()) {
      notes.push(line.trim());
    }
    current = null;
  }
  return { prefix, notes, items };
}

function splitWaitsOn(text) {
  const match = /^(.*?) \(waits on #(\d+)\)\s*$/.exec(text);
  if (!match) {
    return { content: text, waitsOn: null };
  }
  return { content: match[1], waitsOn: Number(match[2]) };
}

// The ids a `todo_create` result minted, from its `Created #4, #5.` line.
function createdIds(prefix) {
  const match = /^Created (#\d+(?:, #\d+)*)/.exec(prefix);
  if (!match) {
    return [];
  }
  return match[1]
    .split(",")
    .map((part) => Number(part.trim().replace(/^#/, "")))
    .filter((id) => Number.isInteger(id));
}

// The list a forgiving call sent under one of the tool's accepted keys. The
// tool's own parser (`extract_list` in crates/hrdr-tools/src/tools/todo.rs)
// also reads a single object, a JSON-encoded array string, a schema echo under
// `{key: {"items": [...]}}` and a bare top-level array; a call in one of those
// shapes draws as the echoed list alone, with nothing marked new or changed.
function argList(parsed, keys) {
  if (!parsed) {
    return [];
  }
  for (const key of keys) {
    const list = parsed[key];
    if (Array.isArray(list)) {
      return list.filter((entry) => entry && typeof entry === "object");
    }
  }
  return [];
}

/** The `todo_create` items the call added. */
function createdItems(parsed) {
  return argList(parsed, ["items", "todos", "tasks"]);
}

/** The `todo_update` changes the call sent, keyed by id. */
function updatedItems(parsed) {
  return argList(parsed, ["updates", "items", "todos"]);
}

// What an update changed about one item, worded as the row's notes.
function changeNotes(update) {
  const notes = [];
  const status = typeof update.status === "string" ? update.status : "";
  if (status) {
    notes.push("status → " + status);
  }
  if (typeof update.content === "string") {
    notes.push("reworded");
  }
  if (typeof update.evidence === "string" && update.evidence.trim()) {
    notes.push("evidence added");
  }
  if ("waits_on" in update) {
    notes.push(
      update.waits_on === null
        ? "link cleared"
        : "waits on #" + String(update.waits_on),
    );
  }
  return notes;
}

/**
 * The visual list diff for a todo call: `{ title, rows, notes, counts, empty }`,
 * where each row is one item of the list in id order with the state the call
 * left it in — `added` (new in a `todo_create`), `removed` (cancelled, struck
 * through), `changed` (named by a `todo_update`) or `unchanged`.
 */
export function todoDiff(item) {
  const name = item?.name || "";
  const parsed = parseArgs(item?.args);
  const list = parseTodoResult(item?.result ?? "");
  const rows = [];
  let added = 0;
  let removed = 0;
  let changed = 0;
  if (name === "todo_create") {
    const minted = new Set(createdIds(list.prefix));
    const contents = new Set(
      createdItems(parsed).map((entry) => String(entry.content ?? "").trim()),
    );
    const isNew = (row) =>
      minted.size > 0 ? minted.has(row.id) : contents.has(row.content);
    for (const row of list.items) {
      const state = isNew(row) ? "added" : row.status === "cancelled" ? "removed" : "unchanged";
      rows.push({ ...row, state, badge: state === "added" ? "NEW" : "", notes: [] });
    }
  } else if (name === "todo_update") {
    const updates = new Map();
    for (const update of updatedItems(parsed)) {
      const id = Number(update.id);
      if (Number.isInteger(id)) {
        updates.set(id, update);
      }
    }
    for (const row of list.items) {
      const update = updates.get(row.id);
      let state = "unchanged";
      if (row.status === "cancelled") {
        state = "removed";
      } else if (update) {
        state = "changed";
      }
      rows.push({
        ...row,
        state,
        badge: "",
        notes: update ? changeNotes(update) : [],
      });
    }
  } else {
    for (const row of list.items) {
      rows.push({
        ...row,
        state: row.status === "cancelled" ? "removed" : "unchanged",
        badge: "",
        notes: [],
      });
    }
  }
  rows.sort((left, right) => left.id - right.id);
  for (const row of rows) {
    if (row.state === "added") {
      added += 1;
    } else if (row.state === "removed") {
      removed += 1;
    } else if (row.state === "changed") {
      changed += 1;
    }
  }
  return {
    title: list.prefix,
    rows,
    notes: list.notes,
    counts: { added, removed, changed, total: rows.length },
    empty: rows.length === 0,
  };
}
