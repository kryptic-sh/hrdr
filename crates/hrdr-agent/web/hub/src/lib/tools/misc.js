// The hub's remaining tool cards: `goal_*`, `agent`, `fetch`, `search`,
// `memory_*` and the generic fallback for any tool without a card of its own
// (an MCP tool, a skill, a tool a later release adds).
//
// Each result is the tool's own text — the goal tools word their state
// (`goal paused: …`), `fetch` and `search` wrap their body in the untrusted
// envelope (`untrusted_block` in crates/hrdr-transcript/src/wrapper.rs) and the
// memory tools answer `saved …`/`updated …`/`deleted …`.

import { argString, clipText, parseArgs, splitLines } from "./args.js";

const UNTRUSTED_OPEN_RE = /^<untrusted-content-[0-9a-f]+(?: [^>]*)?>$/;
const UNTRUSTED_CLOSE_RE = /^<\/untrusted-content-[0-9a-f]+>$/;
const SEARCH_HIT_RE = /^(\d+)\. (.*)$/;
const MEMORY_SAVED_RE = /^(saved|updated|deleted) (\w+) memory '([^']+)'(?: \(type: (\w+)\))?/;

const GOAL_VERBS = {
  goal_set: "set",
  goal_show: "show",
  goal_pause: "pause",
  goal_resume: "resume",
  goal_clear: "clear",
};

/** The `goal_*` card: the goal text, its state and the verb that set it. */
export function goalView(item) {
  const name = item?.name || "";
  const parsed = parseArgs(item?.args) ?? {};
  const result = typeof item?.result === "string" ? item.result.trim() : "";
  const verb = GOAL_VERBS[name] ?? "show";
  const view = {
    verb,
    content: "",
    state: "",
    reason: "",
    note: "",
    result,
  };
  if (verb === "set") {
    view.content = argString(parsed, "content");
    view.state = "pending";
  }
  const lines = splitLines(result);
  const head = lines[0] ?? "";
  let match;
  if ((match = /^goal set( \(replaced the earlier goal\))?: (.*)$/.exec(head))) {
    view.content = view.content || match[2];
    view.note = match[1] ? "replaced" : "";
    view.state = "pending";
  } else if ((match = /^(goal|the goal is already) (paused|resumed|active): (.*)$/.exec(head))) {
    view.state = match[2] === "paused" ? "paused" : "pending";
    view.note = match[1].startsWith("the goal") ? match[2] : "";
    view.content = match[3];
  } else if ((match = /^goal cleared: (.*)$/.exec(head))) {
    view.state = "cleared";
    view.content = match[1];
  } else if ((match = /^[○⏸] (pending|paused): (.*)$/.exec(head))) {
    view.state = match[1];
    view.content = match[2];
  }
  const reason = lines.find((line) => line.startsWith("reason: "));
  if (reason) {
    view.reason = reason.slice("reason: ".length);
  }
  if (/^\(no goal\)$/.test(head)) {
    view.note = "no goal";
  }
  return view;
}

/** The `agent` (sub-agent) card: who ran, on what, and what it reported. */
export function agentView(item) {
  const parsed = parseArgs(item?.args) ?? {};
  return {
    profile: argString(parsed, "agent"),
    model: argString(parsed, "model"),
    cwd: argString(parsed, "cwd"),
    description: argString(parsed, "description"),
    prompt: argString(parsed, "prompt"),
    result: typeof item?.result === "string" ? item.result : "",
  };
}

// The body inside an untrusted envelope and the notes around it: the envelope
// carries the tool's own data, its framing and the family note are harness
// blocks the card does not draw as content.
export function splitUntrusted(text) {
  const lines = splitLines(text);
  const openAt = lines.findIndex((line) => UNTRUSTED_OPEN_RE.test(line));
  if (openAt === -1) {
    return { wrapped: false, body: lines, head: [], notes: [] };
  }
  const closeAt = lines.findIndex(
    (line, at) => at > openAt && UNTRUSTED_CLOSE_RE.test(line),
  );
  const body = closeAt === -1 ? lines.slice(openAt + 1) : lines.slice(openAt + 1, closeAt);
  // The line right after the closing tag is the wrapper's own note, not the
  // tool's; anything past it is the tool's overflow hints.
  const notes = closeAt === -1 ? [] : lines.slice(closeAt + 2);
  return {
    wrapped: true,
    body,
    head: lines.slice(0, openAt),
    notes: notes.filter((line) => line.trim()),
  };
}

/** The `fetch` card: the URL, its host, the extracted page and its notes. */
export function fetchView(item) {
  const parsed = parseArgs(item?.args) ?? {};
  const result = typeof item?.result === "string" ? item.result : "";
  const { body, notes } = splitUntrusted(result);
  const url = argString(parsed, "url") || urlFromHead(result);
  const text = body.join("\n").trim();
  return {
    url,
    host: hostOf(url),
    text,
    lines: text ? text.split("\n").length : 0,
    notes,
  };
}

function urlFromHead(result) {
  const match = /^URL: (\S+)/m.exec(result);
  return match ? match[1] : "";
}

// The display host of a URL, or `""` for one that does not parse or is not
// http(s). The card links only a URL this accepts (`safeUrl`).
function hostOf(url) {
  const safe = safeUrl(url);
  if (!safe) {
    return "";
  }
  try {
    return new URL(safe).host;
  } catch {
    return "";
  }
}

/**
 * The URL a card may link to: an absolute `http(s)` one, or `""`. Everything
 * else — `javascript:`, `data:`, a protocol-relative or relative path — is
 * refused rather than passed to `href`.
 */
export function safeUrl(raw) {
  const text = String(raw ?? "").trim();
  if (!/^https?:\/\//i.test(text)) {
    return "";
  }
  try {
    const parsed = new URL(text);
    return parsed.protocol === "http:" || parsed.protocol === "https:"
      ? parsed.href
      : "";
  } catch {
    return "";
  }
}

/** The `search` card: the query and its numbered hits. */
export function webSearchView(item) {
  const parsed = parseArgs(item?.args) ?? {};
  const result = typeof item?.result === "string" ? item.result : "";
  const { body, notes } = splitUntrusted(result);
  const lines = body.length > 0 ? body : splitLines(result);
  const hits = [];
  let current = null;
  for (const line of lines) {
    const hit = SEARCH_HIT_RE.exec(line.trim());
    if (hit) {
      current = {
        index: Number(hit[1]),
        title: hit[2].trim(),
        url: "",
        domain: "",
        snippet: "",
      };
      hits.push(current);
      continue;
    }
    if (!current || !line.trim()) {
      continue;
    }
    const text = line.trim();
    if (/^https?:\/\//i.test(text) && !current.url) {
      current.url = text;
      current.domain = hostOf(text);
      continue;
    }
    current.snippet = current.snippet ? current.snippet + " " + text : text;
  }
  return {
    query: argString(parsed, "query"),
    hits,
    notes,
    text: lines.join("\n").trim(),
  };
}

/** The `memory_*` card: the memory's name, scope, type and body or outcome. */
export function memoryView(item) {
  const name = item?.name || "";
  const parsed = parseArgs(item?.args) ?? {};
  const result = typeof item?.result === "string" ? item.result : "";
  const saved = MEMORY_SAVED_RE.exec(result.trim());
  return {
    tool: name,
    verb: saved ? saved[1] : "",
    scope: argString(parsed, "scope") || (saved ? saved[2] : ""),
    name: argString(parsed, "name") || (saved ? saved[3] : ""),
    memType: argString(parsed, "type") || (saved ? saved[4] || "" : ""),
    description: argString(parsed, "description"),
    query: argString(parsed, "query"),
    body: argString(parsed, "body"),
    result,
  };
}

const ARG_ROW_MAX_CHARS = 200;

/**
 * The generic card's argument rows: one `key`/`value` pair per argument, the
 * value clipped to one line, so a large JSON argument never dumps raw. A
 * non-object argument (a bare string or array) becomes one unlabelled row.
 */
export function genericArgs(item) {
  const raw = item?.args;
  if (raw === null || raw === undefined || String(raw).trim() === "") {
    return { rows: [], raw: "" };
  }
  const parsed = parseArgs(raw);
  if (!parsed) {
    return { rows: [], raw: clipText(String(raw), ARG_ROW_MAX_CHARS) };
  }
  const rows = Object.keys(parsed)
    .sort()
    .map((key) => ({ key, value: clipText(plainValue(parsed[key]), ARG_ROW_MAX_CHARS) }));
  return { rows, raw: "" };
}

function plainValue(value) {
  if (typeof value === "string") {
    return value;
  }
  try {
    return JSON.stringify(value) ?? "";
  } catch {
    return String(value);
  }
}
