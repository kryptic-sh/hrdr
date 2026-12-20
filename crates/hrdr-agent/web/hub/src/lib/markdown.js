// Sanitized GFM Markdown rendering shared by the hub PWA and tests.

import { Marked } from "marked";
import DOMPurify from "dompurify";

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

DOMPurify.addHook("uponSanitizeAttribute", (node, hookEvent) => {
  if (hookEvent.attrName !== "class") {
    return;
  }
  const tag = node && node.tagName ? node.tagName.toLowerCase() : "";
  if (
    (tag === "code" || tag === "pre") &&
    LANGUAGE_CLASS_RE.test(hookEvent.attrValue)
  ) {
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
markdownParser.use({ gfm: true, breaks: false });

const cache = new Map();
const stats = {
  parses: 0,
  cacheHits: 0,
  cacheMisses: 0,
};

function asSource(value) {
  return typeof value === "string" ? value : String(value ?? "");
}

function parseAndSanitize(source) {
  stats.parses += 1;
  const raw = markdownParser.parse(source, { async: false });
  const dirty = typeof raw === "string" ? raw : "";
  return DOMPurify.sanitize(dirty, MARKDOWN_SANITIZE_CONFIG);
}

export function renderMarkdown(text) {
  return parseAndSanitize(asSource(text));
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

export function resetMarkdownState() {
  clearMarkdownCache();
  resetMarkdownStats();
}
