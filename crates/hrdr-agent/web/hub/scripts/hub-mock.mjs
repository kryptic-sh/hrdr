// Mock hub responses shared by the PWA's e2e specs and the screenshot capture.
//
// One copy of the session shape, the SSE envelope and the JSON reply keeps the
// specs and the docs capture from drifting apart.

export const E1 = "0123456789abcdef0123456789abcdef";

export function makeSession(overrides = {}) {
  return {
    hub_session_id: "hs_a",
    session_id: "sess-a",
    session_name: "alpha",
    machine: "box",
    node_fingerprint: "sha256:" + "a".repeat(64),
    connected: true,
    run_state: "idle",
    provider: "provider",
    model: "model",
    cwd: "/tmp",
    ...overrides,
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

export async function respondJson(route, data, status = 200, extraHeaders = {}) {
  await route.fulfill({
    status,
    contentType: "application/json",
    headers: { "Cache-Control": "no-store", ...extraHeaders },
    body: JSON.stringify(data),
  });
}
