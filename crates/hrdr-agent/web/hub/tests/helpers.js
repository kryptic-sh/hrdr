import { vi } from "vitest";
import { buildAuthCookie, readAuthCookie } from "../src/lib/auth-cookie.js";

export const E1 = "0123456789abcdef0123456789abcdef";
export const E2 = "fedcba9876543210fedcba9876543210";

// Stores a bearer token in the page's auth cookie, the way the app does on
// sign-in, so a component test boots already signed in.
export function storeAuthToken(token) {
  document.cookie = buildAuthCookie(token, { secure: false });
}

export function storedAuthToken() {
  return readAuthCookie(document.cookie);
}

export function makeSession(overrides = {}) {
  return {
    hub_session_id: "hs_a",
    session_id: "sess-a",
    session_name: "session a",
    machine: "machine-a",
    node_fingerprint: "sha256:" + "a".repeat(64),
    connected: true,
    run_state: "idle",
    provider: "provider",
    model: "model",
    cwd: "/tmp",
    ...overrides,
  };
}

export function jsonResponse(data, status = 200) {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => data,
    text: async () => JSON.stringify(data),
    body: null,
  };
}

export function authResponse(mode) {
  return {
    ok: true,
    status: 200,
    text: async () => JSON.stringify({ mode }),
    json: async () => ({ mode }),
    body: null,
  };
}

export function errorResponse(status) {
  return {
    ok: false,
    status,
    json: async () => ({ error: "error " + status }),
    text: async () => "error " + status,
    body: null,
  };
}

export function hangingStreamResponse() {
  return {
    ok: true,
    status: 200,
    headers: {},
    body: {
      getReader() {
        return {
          read: () => new Promise(() => {}),
          cancel: async () => {},
          releaseLock() {},
        };
      },
      cancel: async () => {},
    },
  };
}

export function sseFrame(seq, kind, fields = {}, epoch = E1) {
  return (
    "data: " +
    JSON.stringify({
      seq,
      stream_epoch: epoch,
      ts: 1,
      session_id: "sess-a",
      event: { kind, ...fields },
      truncated: false,
    }) +
    "\n\n"
  );
}

export function controlFrame(payload) {
  const event = typeof payload === "string" ? payload : JSON.stringify(payload);
  return "event: hrdr-control\ndata: " + event + "\n\n";
}

export function sseResponse(chunks) {
  const encoder = new TextEncoder();
  const stream = new ReadableStream({
    start(controller) {
      for (const chunk of chunks) {
        controller.enqueue(encoder.encode(chunk));
      }
      controller.close();
    },
  });
  return {
    ok: true,
    status: 200,
    headers: { "content-type": "text/event-stream" },
    body: stream,
  };
}

// A stream the test pushes frames into whenever it wants; it stays open until
// `close()` is called, so a test can assert on the page between events.
export function controllableSse() {
  const encoder = new TextEncoder();
  let controller = null;
  const body = new ReadableStream({
    start(nextController) {
      controller = nextController;
    },
  });
  return {
    response: {
      ok: true,
      status: 200,
      headers: { "content-type": "text/event-stream" },
      body,
    },
    push(text) {
      controller.enqueue(encoder.encode(text));
    },
    close() {
      controller.close();
    },
  };
}

export function installFetch(handler) {
  const fetchMock = vi.fn(async (input, init = {}) => handler(String(input), init));
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

// POLL_MS in src/App.svelte. Should the two differ, `pollFn` stays null and the
// tests that call it fail.
const POLL_MS = 4000;

// Hold the page's session poll, for the test to call as `pollFn`. Only that timer:
// `waitFor` sets an interval too, which must not take its place, and has to run.
export function capturePollTimer() {
  let pollFn = null;
  const setInterval = window.setInterval.bind(window);
  vi.spyOn(window, "setInterval").mockImplementation((fn, ms, ...args) => {
    if (ms !== POLL_MS) return setInterval(fn, ms, ...args);
    pollFn = fn;
    // No timer has this number, so the page clears none of the real ones with it.
    return 0;
  });
  return {
    get pollFn() {
      return pollFn;
    },
  };
}
