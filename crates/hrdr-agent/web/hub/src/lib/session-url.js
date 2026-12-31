// Pure helpers for keeping the active hub session id in the page URL as
// `?session=<hub_session_id>`. The URL carries the session id and nothing
// else: the bearer token stays in the auth cookie and never goes into a URL.

export const SESSION_QUERY_PARAM = "session";
// A hub session id the page takes from the URL: 1 to 128 ASCII letters,
// digits, `-`, `_`, `.` or `:` — wider than the shapes the hub issues
// (`hs_<hex>`, `hc_<hex>`) on purpose, so an id a later hub version mints
// still round-trips. Anything else, including a percent-encoding that decodes
// to something else, is no session at all.
const SESSION_ID_RE = /^[A-Za-z0-9_.:-]{1,128}$/;

// `raw` when it is a hub session id the page accepts, else "".
export function normalizeSessionId(raw) {
  if (typeof raw !== "string" || !SESSION_ID_RE.test(raw)) {
    return "";
  }
  return raw;
}

// The hub session id a query string names, or "" when it names none the page
// accepts. Takes a search with or without the leading "?".
export function sessionIdFromSearch(search) {
  if (typeof search !== "string" || search === "") {
    return "";
  }
  return normalizeSessionId(
    new URLSearchParams(search).get(SESSION_QUERY_PARAM) || "",
  );
}

// `href` with the session query param set to `sessionId`, or removed when it
// is empty or not a valid id. Every other query param keeps its value and the
// hash stays; URLSearchParams re-serialises the query, so the exact spelling
// of those params can change even though their values do not.
export function sessionUrl(href, sessionId) {
  const url = new URL(href);
  const id = normalizeSessionId(sessionId);
  if (id) {
    url.searchParams.set(SESSION_QUERY_PARAM, id);
  } else {
    url.searchParams.delete(SESSION_QUERY_PARAM);
  }
  return url.href;
}
