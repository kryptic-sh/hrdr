// The hub's `fetch` and `search` cards: the page or the numbered hits out of the
// untrusted envelope, plus the tool's own overflow notes.
//
// `fetch` answers `URL: <url>` and a `wrap_untrusted` block
// (crates/hrdr-tools/src/web.rs), `search` a `Search results for "<q>":` line
// over its own block; each block is `<untrusted-content-<nonce> source="…">`,
// the body, `</untrusted-content-<nonce>>` and the wrapper's note line. Only
// the nonce that opened the block closes it: the wrapper guarantees its per-call
// nonce (16 hex chars) appears nowhere in the body (`boundary_nonce` in
// crates/hrdr-tools/src/lib.rs), so a page carrying a closing tag of its own
// cannot end the block early.

import { argString, parseArgs, splitLines } from "./args.js";

const UNTRUSTED_OPEN_RE = /^<untrusted-content-([0-9a-f]{16})(?: [^>]*)?>$/;
const UNTRUSTED_CLOSE_RE = /^<\/untrusted-content-([0-9a-f]{16})>$/;
const WRAPPER_NOTE_PREFIX = "[The block above, delimited by the ";
const SEARCH_HIT_RE = /^(\d+)\. (.*)$/;

// The body inside an untrusted envelope and the notes around it: the envelope
// carries the tool's own data, its framing and the wrapper's note line are
// harness text the card does not draw as content.
export function splitUntrusted(text) {
  const lines = splitLines(text);
  const openAt = lines.findIndex((line) => UNTRUSTED_OPEN_RE.test(line));
  if (openAt === -1) {
    return { wrapped: false, body: lines, head: [], notes: [] };
  }
  const nonce = UNTRUSTED_OPEN_RE.exec(lines[openAt])[1];
  const closeAt = lines.findIndex(
    (line, at) => at > openAt && closesWith(line, nonce),
  );
  if (closeAt === -1) {
    return {
      wrapped: false,
      body: lines.slice(openAt + 1),
      head: lines.slice(0, openAt),
      notes: [],
    };
  }
  // The wrapper's note line sits right after the closing tag; anything past it
  // is the tool's own (an overflow hint, a truncation marker).
  const afterNote = lines[closeAt + 1]?.startsWith(WRAPPER_NOTE_PREFIX)
    ? closeAt + 2
    : closeAt + 1;
  return {
    wrapped: true,
    body: lines.slice(openAt + 1, closeAt),
    head: lines.slice(0, openAt),
    notes: lines.slice(afterNote).filter((line) => line.trim()),
  };
}

// Whether `line` is the closing tag carrying this block's own nonce.
function closesWith(line, nonce) {
  const close = UNTRUSTED_CLOSE_RE.exec(line);
  return close !== null && close[1] === nonce;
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

/**
 * The `search` card: the query and its numbered hits. Each hit carries the
 * ordinal its line stated and, unlike that ordinal, `position` — its place in
 * the list — which is what a renderer keys rows by, since a title holding a
 * newline can repeat a number.
 */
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
        position: hits.length,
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
