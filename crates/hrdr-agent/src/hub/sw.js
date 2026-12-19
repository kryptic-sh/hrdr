"use strict";

// Static-shell-only service worker for the embedded hrdr hub PWA. It only
// handles same-origin GET requests for the precached shell assets and never
// intercepts the API, SSE streams, authenticated requests, POSTs, cross-origin
// traffic, or the worker script itself.

const CACHE_NAME = "hrdr-hub-shell-v1";
const CACHE_PREFIX = "hrdr-hub-shell-";
const SHELL_PATHS = [
  "/",
  "/index.html",
  "/manifest.webmanifest",
  "/icon-192.png",
  "/icon-512.png"
];
const ORIGIN = self.location.origin;
const SHELL_URLS = SHELL_PATHS.map(function (path) {
  return ORIGIN + path;
});

self.addEventListener("install", function (event) {
  event.waitUntil(
    caches
      .open(CACHE_NAME)
      .then(function (cache) {
        return cache.addAll(SHELL_URLS);
      })
      .then(function () {
        return self.skipWaiting();
      })
  );
});

self.addEventListener("activate", function (event) {
  event.waitUntil(
    caches
      .keys()
      .then(function (keys) {
        return Promise.all(
          keys
            .filter(function (key) {
              return key.indexOf(CACHE_PREFIX) === 0 && key !== CACHE_NAME;
            })
            .map(function (key) {
              return caches.delete(key);
            })
        );
      })
      .then(function () {
        return self.clients.claim();
      })
  );
});

function requestHasAuthHeader(request) {
  const headers = request && request.headers;
  if (!headers) {
    return false;
  }
  if (typeof headers.has === "function") {
    return headers.has("Authorization") || headers.has("Tailscale-User-Login");
  }
  if (typeof headers.get === "function") {
    return Boolean(headers.get("Authorization") || headers.get("Tailscale-User-Login"));
  }
  return false;
}

function handleableUrl(request) {
  if (!request || request.method !== "GET") {
    return null;
  }
  if (requestHasAuthHeader(request)) {
    return null;
  }
  let url;
  try {
    url = new URL(request.url);
  } catch (_) {
    return null;
  }
  if (url.origin !== ORIGIN) {
    return null;
  }
  if (url.pathname === "/sw.js" || url.pathname === "/api" || url.pathname.indexOf("/api/") === 0) {
    return null;
  }
  if (SHELL_PATHS.indexOf(url.pathname) === -1) {
    return null;
  }
  return url;
}

function isCacheableResponse(response, cacheKey) {
  if (!response || !response.ok) {
    return false;
  }
  if (response.type && response.type !== "basic") {
    return false;
  }
  try {
    const responseUrl = response.url || cacheKey;
    if (new URL(responseUrl, ORIGIN).origin !== ORIGIN) {
      return false;
    }
  } catch (_) {
    return false;
  }
  return true;
}

async function networkFirst(request, cacheKey) {
  const cache = await caches.open(CACHE_NAME);
  try {
    const response = await fetch(request);
    if (isCacheableResponse(response, cacheKey)) {
      await cache.put(cacheKey, response.clone());
    }
    return response;
  } catch (err) {
    const cached = await cache.match(cacheKey);
    if (cached) {
      return cached;
    }
    throw err;
  }
}

self.addEventListener("fetch", function (event) {
  const url = handleableUrl(event.request);
  if (!url) {
    return;
  }
  const cacheKey = url.origin + url.pathname;
  event.respondWith(networkFirst(event.request, cacheKey));
});
