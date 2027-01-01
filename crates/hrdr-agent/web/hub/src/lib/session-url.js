// Pure helpers for keeping the active hub session id in the page URL as the
// root path `/<hub_session_id>`. The URL carries the session id and nothing
// else: the bearer token stays in the auth cookie and never goes into a URL.

// A hub session id the page takes from the URL: 1 to 128 ASCII letters,
// digits, `-`, `_`, `.` or `:` — wider than the shapes the hub issues
// (`hs_<hex>`, `hc_<hex>`) on purpose, so an id a later hub version mints
// still round-trips. Anything else, including a percent-encoding that decodes
// to something else, is no session at all.
const SESSION_ID_RE = /^[A-Za-z0-9_.:-]{1,128}$/;

// Root paths the app serves itself. A session id spelled like one of these
// would collide with a route the hub answers, so it names no session; the
// Rust hub server and `scripts/serve-dist.mjs` keep the same list.
const RESERVED_SEGMENTS = new Set([
  "api",
  "assets",
  "sw.js",
  "manifest.webmanifest",
  "index.html",
  "icon-180.png",
  "icon-192.png",
  "icon-512.png",
]);

// `raw` when it is a hub session id the page accepts, else "".
export function normalizeSessionId(raw) {
  if (typeof raw !== "string" || !SESSION_ID_RE.test(raw)) {
    return "";
  }
  if (raw === "." || raw === ".." || RESERVED_SEGMENTS.has(raw)) {
    return "";
  }
  return raw;
}

// The hub session id a pathname names, or "" when it names none the page
// accepts. `/<id>` is the whole path: the root, a deeper path, a trailing
// slash and a percent-encoding that decodes to something outside the id shape
// all name no session.
export function sessionIdFromPathname(pathname) {
  if (typeof pathname !== "string" || !pathname.startsWith("/")) {
    return "";
  }
  const segment = pathname.slice(1);
  if (segment === "" || segment.includes("/")) {
    return "";
  }
  let decoded;
  try {
    decoded = decodeURIComponent(segment);
  } catch {
    return "";
  }
  return normalizeSessionId(decoded);
}

// `href` with the session path set to `/<sessionId>`, or the root path when it
// is empty or not a valid id. Every other query param keeps its value and the
// hash stays; the query string is never re-serialised, so its spelling stays
// as it was too.
export function sessionUrl(href, sessionId) {
  const url = new URL(href);
  const id = normalizeSessionId(sessionId);
  url.pathname = id ? "/" + id : "/";
  return url.href;
}
