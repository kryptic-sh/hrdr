// Sanitized GFM Markdown rendering shared by the hub PWA and tests.

import { Marked } from "marked";
import DOMPurify from "dompurify";
import { highlightBlock, onCodeHighlighterChange } from "./highlight.js";

export const STREAM_MARKDOWN_INTERVAL_MS = 60;
export const MARKDOWN_CACHE_LIMIT = 200;

export const MARKDOWN_ALLOWED_TAGS = [
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "p",
  "ul",
  "ol",
  "li",
  "strong",
  "em",
  "del",
  "a",
  "code",
  "pre",
  "span",
  "blockquote",
  "table",
  "thead",
  "tbody",
  "tr",
  "th",
  "td",
  "hr",
  "br",
];

export const MARKDOWN_ALLOWED_ATTR = [
  "href",
  "title",
  "target",
  "rel",
  "align",
  "start",
];

const MARKDOWN_SANITIZE_CONFIG = {
  ALLOWED_TAGS: MARKDOWN_ALLOWED_TAGS,
  ALLOWED_ATTR: MARKDOWN_ALLOWED_ATTR,
  ALLOW_DATA_ATTR: false,
  ALLOW_UNKNOWN_PROTOCOLS: false,
  // Explicit scheme allowlist: http(s), mailto, fragment/root-relative paths
  // and scheme-less relative URLs; javascript:/data:/vbscript: are refused.
  ALLOWED_URI_REGEXP: /^(?:(?:https?|mailto):|[^a-z]|[a-z+.-]+(?:[^a-z+.-:]|$))/i,
  FORBID_TAGS: [
    "script",
    "style",
    "iframe",
    "img",
    "svg",
    "math",
    "form",
    "input",
    "button",
    "textarea",
    "select",
    "option",
    "object",
    "embed",
    "link",
    "meta",
    "base",
  ],
  FORBID_ATTR: [
    "style",
    "src",
    "srcset",
    "onabort",
    "onclick",
    "onerror",
    "onload",
    "onmouseover",
    "onfocus",
    "oninput",
    "onsubmit",
  ],
};

const EXTERNAL_LINK_RE = /^(?:https?:|\/\/)/i;
const LANGUAGE_CLASS_RE = /^language-[A-Za-z0-9_+-]+$/;
const HIGHLIGHT_CLASS_RE = /^hl-[0-9a-f]{6}$/;
const HIGHLIGHT_COLOR_RE = /^#[0-9a-f]{6}$/;
// The fence's info string, first word only; anything else is not a language.
const CODE_LANG_RE = /^[A-Za-z0-9_+-]+$/;
const FENCE_OPEN_RE = /^ {0,3}(`{3,}|~{3,})/;
const FENCE_CLOSE_RE = /^ {0,3}(`{3,}|~{3,})[ \t]*$/;

/**
 * Whether a `code` token is a fenced block whose closing fence has not arrived
 * yet. An unclosed fence runs to the end of the reply, so while the reply
 * streams it is the one block that changes on every reparse — highlighting it
 * each time would re-colour the block from its first line on every tick.
 */
function isUnclosedFence(token) {
  if (token.codeBlockStyle === "indented") {
    return false;
  }
  const lines = String(token.raw ?? "").split("\n");
  while (lines.length > 0 && lines[lines.length - 1].trim() === "") {
    lines.pop();
  }
  const open = FENCE_OPEN_RE.exec(lines[0] ?? "");
  if (open === null) {
    return false;
  }
  if (lines.length === 1) {
    return true;
  }
  const close = FENCE_CLOSE_RE.exec(lines[lines.length - 1]);
  return !(
    close !== null &&
    close[1][0] === open[1][0] &&
    close[1].length >= open[1].length
  );
}

DOMPurify.addHook("uponSanitizeAttribute", (node, hookEvent) => {
  if (hookEvent.attrName !== "class") {
    return;
  }
  const tag = node && node.tagName ? node.tagName.toLowerCase() : "";
  const value = hookEvent.attrValue;
  const keep =
    ((tag === "code" || tag === "pre") && LANGUAGE_CLASS_RE.test(value)) ||
    (tag === "span" && HIGHLIGHT_CLASS_RE.test(value));
  if (keep) {
    hookEvent.forceKeepAttr = true;
  } else {
    hookEvent.keepAttr = false;
  }
});

DOMPurify.addHook("afterSanitizeAttributes", (node) => {
  if (!node || node.tagName !== "A") {
    return;
  }
  const href = node.getAttribute("href") || "";
  if (EXTERNAL_LINK_RE.test(href)) {
    node.setAttribute("target", "_blank");
    node.setAttribute("rel", "noopener noreferrer");
  } else {
    node.removeAttribute("target");
    node.removeAttribute("rel");
  }
});

const markdownParser = new Marked();
markdownParser.use({
  gfm: true,
  breaks: false,
  renderer: {
    code(token) {
      const { text, lang } = token;
      const language = (lang || "").trim().split(/\s+/)[0] || "";
      const body = text ? text.replace(/\n$/, "") + "\n" : "";
      return renderCodeBlock(language, body, !(streamingParse && isUnclosedFence(token)));
    },
  },
});

// True while `markdownParser.parse` runs for a streaming render: the code
// renderer is one module-level callback and every parse here is synchronous.
let streamingParse = false;

const cache = new Map();
const stats = {
  parses: 0,
  cacheHits: 0,
  cacheMisses: 0,
};

function asSource(value) {
  return typeof value === "string" ? value : String(value ?? "");
}

function escapeHtml(text) {
  return text
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

/**
 * `rows` of `{ fg, text }` spans as `hl-*` markup, or null when a colour is
 * unusable or the rows do not spell out `body` (an empty or short answer from
 * the highlighter must not cost the block its text).
 */
function highlightSpans(rows, body) {
  let html = "";
  let text = "";
  for (const row of rows) {
    for (const span of row) {
      if (!span || !HIGHLIGHT_COLOR_RE.test(span.fg)) {
        return null;
      }
      const piece = String(span.text ?? "");
      text += piece;
      html += `<span class="hl-${span.fg.slice(1)}">${escapeHtml(piece)}</span>`;
    }
  }
  return text === body ? html : null;
}

/**
 * One code block's markup: its body highlighted by the fence's language through
 * the shared highlighter, or escaped plain text when no grammar, no highlighter
 * is available or `highlight` is false. Both paths keep the block's text byte
 * for byte, so a streaming block does not reflow as it grows.
 */
function renderCodeBlock(language, body, highlight) {
  const langClass = CODE_LANG_RE.test(language)
    ? ` class="language-${language}"`
    : "";
  const block = highlight ? highlightBlock(language, body) : null;
  const content =
    block === null || block.plain ? null : highlightSpans(block.rows, body);
  return `<pre><code${langClass}>${content === null ? escapeHtml(body) : content}</code></pre>\n`;
}

function parseAndSanitize(source, streaming = false) {
  stats.parses += 1;
  streamingParse = streaming;
  let raw;
  try {
    raw = markdownParser.parse(source, { async: false });
  } finally {
    streamingParse = false;
  }
  const dirty = typeof raw === "string" ? raw : "";
  return DOMPurify.sanitize(dirty, MARKDOWN_SANITIZE_CONFIG);
}

/**
 * Render `text` as sanitized GFM. With `streaming`, a fenced code block whose
 * closing fence has not arrived yet is rendered plain, and the highlighter runs
 * on it once the reply closes it (or once a non-streaming render sees it).
 */
export function renderMarkdown(text, { streaming = false } = {}) {
  return parseAndSanitize(asSource(text), Boolean(streaming));
}

export function renderMarkdownCached(entryKey, text) {
  const key = String(entryKey ?? "");
  const source = asSource(text);
  const hit = cache.get(key);
  if (hit && hit.text === source) {
    cache.delete(key);
    cache.set(key, hit);
    stats.cacheHits += 1;
    return hit.html;
  }
  stats.cacheMisses += 1;
  const html = parseAndSanitize(source);
  cache.delete(key);
  cache.set(key, { text: source, html });
  while (cache.size > MARKDOWN_CACHE_LIMIT) {
    const oldest = cache.keys().next().value;
    cache.delete(oldest);
  }
  return html;
}

export function markdownStats() {
  return {
    parses: stats.parses,
    cacheHits: stats.cacheHits,
    cacheMisses: stats.cacheMisses,
    cacheSize: cache.size,
    cacheLimit: MARKDOWN_CACHE_LIMIT,
  };
}

export function resetMarkdownStats() {
  stats.parses = 0;
  stats.cacheHits = 0;
  stats.cacheMisses = 0;
}

export function clearMarkdownCache() {
  cache.clear();
}

// A block rendered before the shared highlighter is installed is plain, so the
// cache must not keep serving that plain HTML once one is installed.
onCodeHighlighterChange(() => clearMarkdownCache());

export function resetMarkdownState() {
  clearMarkdownCache();
  resetMarkdownStats();
}
