// @vitest-environment node
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { fileURLToPath } from "node:url";
import { describe, it } from "vitest";

const HUB_DIR = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const DIST_DIR = path.join(HUB_DIR, "dist");
const ORIGIN = "https://hub.example";

function builtShellPaths() {
  const entries = fs.readdirSync(DIST_DIR, { recursive: true });
  const assets = entries
    .map((entry) => String(entry).split(path.sep).join("/"))
    .filter((entry) => entry.startsWith("assets/"))
    .map((entry) => "/" + entry)
    .sort();
  return [
    "/",
    "/index.html",
    "/manifest.webmanifest",
    "/icon-180.png",
    "/icon-192.png",
    "/icon-512.png",
    ...assets,
  ];
}

function makeResponse(body, options = {}) {
  return {
    ok: options.ok !== undefined ? options.ok : true,
    status: options.status !== undefined ? options.status : 200,
    type: options.type !== undefined ? options.type : "basic",
    url: options.url !== undefined ? options.url : "",
    body,
    clone() {
      return makeResponse(body, options);
    },
  };
}

function makeRequest(url, options = {}) {
  const headers = new Map();
  for (const [name, value] of Object.entries(options.headers || {})) {
    headers.set(String(name).toLowerCase(), String(value));
  }
  return {
    url,
    method: options.method || "GET",
    mode: options.mode,
    headers: {
      has(name) {
        return headers.has(String(name).toLowerCase());
      },
      get(name) {
        return headers.get(String(name).toLowerCase());
      },
    },
  };
}

function createSwRuntime() {
  const listeners = new Map();
  const fetchCalls = [];
  const cacheStores = new Map();
  const deleteCalls = [];
  let skipWaitingCalls = 0;
  let claimCalls = 0;
  let nextFetch = async () => makeResponse("network");
  const cacheObject = (name) => {
    if (!cacheStores.has(name)) {
      cacheStores.set(name, new Map());
    }
    const store = cacheStores.get(name);
    return {
      async addAll(urls) {
        for (const url of urls) {
          store.set(url, makeResponse("precached"));
        }
      },
      async put(key, response) {
        store.set(key, response);
      },
      async match(key) {
        return store.get(key);
      },
    };
  };
  const caches = {
    async open(name) {
      return cacheObject(name);
    },
    async keys() {
      return Array.from(cacheStores.keys());
    },
    async delete(name) {
      deleteCalls.push(name);
      return cacheStores.delete(name);
    },
  };
  const self = {
    location: { origin: ORIGIN },
    addEventListener(type, handler) {
      listeners.set(type, handler);
    },
    async skipWaiting() {
      skipWaitingCalls += 1;
    },
    clients: {
      async claim() {
        claimCalls += 1;
      },
    },
  };
  const sandbox = {
    self,
    caches,
    fetch: async (request) => {
      fetchCalls.push(request);
      return nextFetch(request);
    },
    URL,
    Promise,
    console,
  };
  sandbox.globalThis = sandbox;
  const source = fs.readFileSync(path.join(DIST_DIR, "sw.js"), "utf8");
  vm.runInNewContext(source, sandbox);
  return {
    listeners,
    fetchCalls,
    cacheStores,
    deleteCalls,
    setFetch(fn) {
      nextFetch = fn;
    },
    counts() {
      return { skipWaiting: skipWaitingCalls, claim: claimCalls };
    },
  };
}

async function dispatchLifecycle(runtime, type) {
  const handler = runtime.listeners.get(type);
  assert.equal(typeof handler, "function", "missing " + type + " listener");
  const waits = [];
  handler({
    waitUntil(promise) {
      waits.push(promise);
    },
  });
  await Promise.all(waits);
}

async function dispatchFetch(runtime, request) {
  const handler = runtime.listeners.get("fetch");
  assert.equal(typeof handler, "function", "missing fetch listener");
  let responded = false;
  let responsePromise = null;
  handler({
    request,
    respondWith(promise) {
      responded = true;
      responsePromise = Promise.resolve(promise);
    },
  });
  return { responded, responsePromise };
}

describe("built hub service worker", () => {
  it("precaches every versioned built shell asset and cleans old shell caches", async () => {
    const runtime = createSwRuntime();
    await dispatchLifecycle(runtime, "install");
    const store = runtime.cacheStores.get("hrdr-hub-shell-v3");
    assert.ok(store, "install must open hrdr-hub-shell-v3");
    const expected = builtShellPaths();
    assert.ok(expected.some((p) => p.startsWith("/assets/")), "expected hashed built assets");
    assert.ok(
      expected.some((p) => /^\/assets\/transcript_core_bg-[A-Za-z0-9_-]+\.wasm$/.test(p)),
      "expected the hashed transcript-core wasm in the shell",
    );
    assert.ok(
      expected.some((p) => /^\/assets\/transcript_core-[A-Za-z0-9_-]+\.js$/.test(p)),
      "expected the hashed transcript-core glue in the shell",
    );
    assert.equal(expected.includes("/sw.js"), false, "service worker must not precache itself");
    assert.deepEqual(Array.from(store.keys()).sort(), expected.map((p) => ORIGIN + p).sort());
    assert.equal(runtime.counts().skipWaiting, 1, "install must call skipWaiting");

    runtime.cacheStores.set("hrdr-hub-shell-v2", new Map());
    runtime.cacheStores.set("unrelated-cache", new Map());
    await dispatchLifecycle(runtime, "activate");
    assert.equal(runtime.cacheStores.has("hrdr-hub-shell-v2"), false);
    assert.equal(runtime.cacheStores.has("unrelated-cache"), true);
    assert.equal(runtime.cacheStores.has("hrdr-hub-shell-v3"), true);
    assert.equal(runtime.counts().claim, 1, "activate must claim clients");
  });

  it("serves shell requests network-first with cache fallback and only caches safe responses", async () => {
    const runtime = createSwRuntime();
    await dispatchLifecycle(runtime, "install");
    const store = runtime.cacheStores.get("hrdr-hub-shell-v3");
    const assetPath = builtShellPaths().find((p) => p.startsWith("/assets/"));
    assert.ok(assetPath, "expected a built asset in the shell");

    runtime.setFetch(async () => makeResponse("network-root", { url: ORIGIN + "/" }));
    const rootFetch = await dispatchFetch(runtime, makeRequest(ORIGIN + "/?ignored=1"));
    assert.equal(rootFetch.responded, true);
    assert.equal((await rootFetch.responsePromise).body, "network-root");
    assert.equal(store.has(ORIGIN + "/"), true, "query must be stripped from cache key");
    assert.equal(store.has(ORIGIN + "/?ignored=1"), false);
    assert.equal(store.get(ORIGIN + "/").body, "network-root");

    runtime.setFetch(async () => makeResponse("network-icon", { url: ORIGIN + "/icon-512.png" }));
    const iconFetch = await dispatchFetch(runtime, makeRequest(ORIGIN + "/icon-512.png"));
    assert.equal(iconFetch.responded, true);
    assert.equal((await iconFetch.responsePromise).body, "network-icon");
    assert.equal(store.get(ORIGIN + "/icon-512.png").body, "network-icon");

    runtime.setFetch(async () => makeResponse("network-asset", { url: ORIGIN + assetPath }));
    const assetFetch = await dispatchFetch(runtime, makeRequest(ORIGIN + assetPath));
    assert.equal(assetFetch.responded, true);
    assert.equal((await assetFetch.responsePromise).body, "network-asset");
    assert.equal(store.get(ORIGIN + assetPath).body, "network-asset");

    runtime.setFetch(async () => {
      throw new Error("offline");
    });
    const offlineFetch = await dispatchFetch(runtime, makeRequest(ORIGIN + "/"));
    assert.equal(offlineFetch.responded, true);
    assert.equal((await offlineFetch.responsePromise).body, "network-root");
    const offlineAssetFetch = await dispatchFetch(runtime, makeRequest(ORIGIN + assetPath));
    assert.equal((await offlineAssetFetch.responsePromise).body, "network-asset");

    const manifestKey = ORIGIN + "/manifest.webmanifest";
    const beforeManifest = store.get(manifestKey);
    for (const [status, type] of [
      [401, "basic"],
      [404, "basic"],
      [500, "basic"],
      [200, "opaque"],
    ]) {
      runtime.setFetch(async () =>
        makeResponse("bad-" + status + "-" + type, {
          ok: status === 200,
          status,
          type,
          url: manifestKey,
        }),
      );
      const result = await dispatchFetch(runtime, makeRequest(manifestKey));
      assert.equal(result.responded, true);
      const response = await result.responsePromise;
      assert.equal(response.status, status);
      assert.equal(store.get(manifestKey), beforeManifest, `must not cache ${status}/${type}`);
    }
  });

  it("serves the app shell for a navigation to a session deep link, online and offline", async () => {
    const runtime = createSwRuntime();
    await dispatchLifecycle(runtime, "install");
    const store = runtime.cacheStores.get("hrdr-hub-shell-v3");
    const navigate = (path, options = {}) =>
      makeRequest(ORIGIN + path, { mode: "navigate", ...options });

    // Online, the hub's answer to `/hs_a` is the shell; it lands under the
    // shell entry, so the same deep link still loads offline.
    runtime.setFetch(async () => makeResponse("network-shell", { url: ORIGIN + "/hs_a" }));
    const deep = await dispatchFetch(runtime, navigate("/hs_a"));
    assert.equal(deep.responded, true);
    assert.equal((await deep.responsePromise).body, "network-shell");
    assert.equal(store.get(ORIGIN + "/").body, "network-shell");

    // A failed deep-link fetch never replaces the cached shell.
    runtime.setFetch(async () =>
      makeResponse("not-found", { ok: false, status: 404, url: ORIGIN + "/hs_gone" }),
    );
    const gone = await dispatchFetch(runtime, navigate("/hs_gone"));
    assert.equal((await gone.responsePromise).status, 404);
    assert.equal(store.get(ORIGIN + "/").body, "network-shell");

    runtime.setFetch(async () => {
      throw new Error("offline");
    });
    for (const path of ["/hs_a", "/hs_b?keep=1"]) {
      const offlineDeep = await dispatchFetch(runtime, navigate(path));
      assert.equal(offlineDeep.responded, true, path);
      assert.equal((await offlineDeep.responsePromise).body, "network-shell", path);
    }
    assert.equal(store.has(ORIGIN + "/hs_b"), false, "a deep link is cached under the shell entry only");

    // Only a navigation is a deep link: the same path as a subresource fetch,
    // a build asset's own path and the API stay unhandled.
    runtime.setFetch(async () => makeResponse("network"));
    const fetchCountBefore = runtime.fetchCalls.length;
    for (const request of [
      makeRequest(ORIGIN + "/hs_a"),
      navigate("/assets/not-built.js"),
      navigate("/api/auth"),
      navigate("/sw.js"),
    ]) {
      const result = await dispatchFetch(runtime, request);
      assert.equal(result.responded, false, `${request.mode || "fetch"} ${request.url}`);
    }
    assert.equal(runtime.fetchCalls.length, fetchCountBefore);
  });

  it("bypasses API, SSE, auth, POST, cross-origin and sw.js traffic", async () => {
    const runtime = createSwRuntime();
    await dispatchLifecycle(runtime, "install");
    const store = runtime.cacheStores.get("hrdr-hub-shell-v3");
    const bypassCases = [
      makeRequest(ORIGIN + "/api/sessions"),
      makeRequest(ORIGIN + "/api/auth"),
      makeRequest(ORIGIN + "/api/sessions/hs_fake/stream", {
        headers: { Accept: "text/event-stream" },
      }),
      makeRequest(ORIGIN + "/", { method: "POST" }),
      makeRequest("https://elsewhere.example/"),
      makeRequest(ORIGIN + "/", { headers: { Authorization: "Bearer secret" } }),
      makeRequest(ORIGIN + "/", { headers: { "Tailscale-User-Login": "alice@example.com" } }),
      makeRequest(ORIGIN + "/sw.js"),
      makeRequest(ORIGIN + "/not-in-shell"),
    ];
    const fetchCountBefore = runtime.fetchCalls.length;
    const cacheKeysBefore = Array.from(store.keys()).sort();
    for (const request of bypassCases) {
      runtime.setFetch(async () => {
        throw new Error("bypassed request must not fetch");
      });
      const result = await dispatchFetch(runtime, request);
      assert.equal(result.responded, false, `must not intercept ${request.method} ${request.url}`);
      assert.equal(result.responsePromise, null);
    }
    assert.equal(runtime.fetchCalls.length, fetchCountBefore);
    assert.deepEqual(Array.from(store.keys()).sort(), cacheKeysBefore);
  });
});
