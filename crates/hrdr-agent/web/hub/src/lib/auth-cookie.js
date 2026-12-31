// Pure helpers for the hub PWA's persistent bearer-token cookie. The cookie is
// read by the page's own script only: API and SSE requests still authenticate
// with the Authorization header built from the token.

export const AUTH_COOKIE_NAME = "hrdr_hub_token";
export const AUTH_COOKIE_PATH = "/";
// Thirty days: long enough that a new tab or installed-app start stays signed
// in without the token living forever on a shared device.
export const AUTH_COOKIE_MAX_AGE_SECS = 30 * 24 * 60 * 60;

export function encodeAuthCookieValue(value) {
  return encodeURIComponent(String(value));
}

export function decodeAuthCookieValue(raw) {
  if (typeof raw !== "string") {
    return "";
  }
  try {
    return decodeURIComponent(raw);
  } catch {
    return "";
  }
}

export function cookieSecureForProtocol(protocol) {
  return protocol === "https:";
}

function cookieHeader(name, value, maxAgeSecs, secure) {
  const parts = [
    name + "=" + value,
    "Path=" + AUTH_COOKIE_PATH,
    "Max-Age=" + maxAgeSecs,
    "SameSite=Strict",
  ];
  if (secure) {
    parts.push("Secure");
  }
  return parts.join("; ");
}

export function buildAuthCookie(token, { secure = false } = {}) {
  return cookieHeader(
    AUTH_COOKIE_NAME,
    encodeAuthCookieValue(token),
    AUTH_COOKIE_MAX_AGE_SECS,
    secure,
  );
}

export function buildClearAuthCookie({ secure = false } = {}) {
  return cookieHeader(AUTH_COOKIE_NAME, "", 0, secure);
}

// The decoded token from a `document.cookie` string, or "" when the cookie is
// absent or its value cannot be decoded.
export function readAuthCookie(cookieHeader) {
  if (typeof cookieHeader !== "string" || cookieHeader === "") {
    return "";
  }
  for (const pair of cookieHeader.split(";")) {
    const separator = pair.indexOf("=");
    if (separator < 0) {
      continue;
    }
    if (pair.slice(0, separator).trim() !== AUTH_COOKIE_NAME) {
      continue;
    }
    return decodeAuthCookieValue(pair.slice(separator + 1).trim());
  }
  return "";
}
