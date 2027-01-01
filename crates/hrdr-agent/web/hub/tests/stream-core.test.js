import { describe, expect, it } from "vitest";
import {
  FAILED_TURN_NOTE_PREFIX,
  STREAM_RETRY_INITIAL_MS,
  STREAM_RETRY_MAX_MS,
  applyAskReplyResult,
  applySessionEvent,
  applyStreamControl,
  applyStreamEnvelope,
  askOutcomeLabel,
  authFailureMessage,
  authUiState,
  buildAuthHeaders,
  buildStreamHeaders,
  clearStreamCursor,
  computeRetryDelay,
  createSessionRefreshController,
  createSseParser,
  isSessionOnline,
  nextRetryState,
  parseAuthMode,
  parseStreamCursor,
  planSelection,
  sentBearerAuth,
  settleAskCards,
  streamHttpAction,
  failedTurnNote,
} from "../src/lib/stream-core.js";

const E1 = "0123456789abcdef0123456789abcdef";
const E2 = "fedcba9876543210fedcba9876543210";
const encoder = new TextEncoder();

function collect(chunks) {
  const out = [];
  const parser = createSseParser((evt) => out.push(evt));
  for (const chunk of chunks) {
    parser.push(chunk);
  }
  parser.finish();
  return out;
}
function bytes(text) {
  return encoder.encode(text);
}
function newState() {
  return { streamEpoch: "", lastSeq: 0, lastEventId: null };
}
function envJson(epoch, seq, kind) {
  return JSON.stringify({
    seq,
    stream_epoch: epoch,
    ts: 1,
    session_id: "sess",
    event: { kind },
    truncated: false,
  });
}
function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}
const tick = () => new Promise((resolve) => setImmediate(resolve));

describe("auth and offline helpers", () => {
  it("parses only valid auth mode metadata", () => {
    expect(parseAuthMode('{"mode":"bearer"}')).toBe("bearer");
    expect(parseAuthMode('{"mode":"tailscale"}')).toBe("tailscale");
    for (const invalid of [
      null,
      undefined,
      "",
      "null",
      "{}",
      "[]",
      '"bearer"',
      '{"mode":"Bearer"}',
      '{"mode":"other"}',
      '{"mode":1}',
      '{"mode":true}',
      '{"mode":["bearer"]}',
      "{not json",
      '{"mode":"bearer"',
      { mode: "bearer" },
    ]) {
      expect(parseAuthMode(invalid), `parseAuthMode accepted ${String(invalid)}`).toBeNull();
    }
  });

  it("maps auth modes to modal and sign-out UI state", () => {
    const tailscaleUi = {
      kind: "tailscale",
      tokenForm: false,
      signout: false,
      retry: true,
      clearStoredToken: true,
    };
    const bearerNoToken = {
      kind: "bearer",
      tokenForm: true,
      signout: false,
      retry: false,
      clearStoredToken: false,
    };
    const bearerToken = {
      kind: "bearer",
      tokenForm: true,
      signout: true,
      retry: false,
      clearStoredToken: false,
    };
    const unknownUi = {
      kind: "unknown",
      tokenForm: false,
      signout: false,
      retry: true,
      clearStoredToken: false,
    };
    expect(authUiState("tailscale", true)).toEqual(tailscaleUi);
    expect(authUiState("tailscale", false)).toEqual(tailscaleUi);
    expect(authUiState("bearer", false)).toEqual(bearerNoToken);
    expect(authUiState("bearer", true)).toEqual(bearerToken);
    expect(authUiState("bearer", "")).toEqual(bearerNoToken);
    expect(authUiState("unknown", true)).toEqual(unknownUi);
    expect(authUiState(null, true)).toEqual(unknownUi);
    expect(authUiState("other", false)).toEqual(unknownUi);

    expect(sentBearerAuth("bearer", "tok")).toBe(true);
    expect(sentBearerAuth("bearer", "  tok  ")).toBe(true);
    expect(sentBearerAuth("bearer", "")).toBe(false);
    expect(sentBearerAuth("bearer", "   ")).toBe(false);
    expect(sentBearerAuth("bearer", null)).toBe(false);
    expect(sentBearerAuth("tailscale", "tok")).toBe(false);
    expect(sentBearerAuth("unknown", "tok")).toBe(false);

    expect(authFailureMessage("bearer", "tok", true)).toBe("Invalid or expired bearer token.");
    expect(authFailureMessage("bearer", "tok", false)).toBe("");
    expect(authFailureMessage("bearer", "", true)).toBe("");
    expect(authFailureMessage("unknown", "tok", false)).toBe("");
    expect(authFailureMessage("unknown", "tok", true)).toBe("");
    expect(authFailureMessage("tailscale", "", false)).toContain("Tailscale");
    expect(authFailureMessage("tailscale", "", true)).toContain("Tailscale");
  });

  it("builds auth headers without mutating the supplied headers", () => {
    const extra = { Accept: "text/event-stream", Authorization: "Bearer stale" };
    const bearerHeaders = buildAuthHeaders("bearer", "tok", extra);
    expect(bearerHeaders.Authorization).toBe("Bearer tok");
    expect(bearerHeaders.Accept).toBe("text/event-stream");
    expect(extra.Authorization).toBe("Bearer stale");
    expect(bearerHeaders).not.toBe(extra);

    for (const [mode, token] of [
      ["tailscale", "tok"],
      ["unknown", "tok"],
      ["bearer", ""],
      ["bearer", "   "],
      ["bearer", null],
      ["bearer", undefined],
    ]) {
      const headers = buildAuthHeaders(mode, token, {
        Accept: "text/event-stream",
        Authorization: "Bearer stale",
        authorization: "Bearer stale2",
      });
      expect(headers.Authorization, `${mode}/${String(token)}`).toBeUndefined();
      expect(headers.authorization).toBeUndefined();
      expect(headers.Accept).toBe("text/event-stream");
    }

    expect(buildAuthHeaders("tailscale", "tok", { "Last-Event-ID": E1 + ":7" })).toEqual({
      "Last-Event-ID": E1 + ":7",
    });
    const composed = buildAuthHeaders(
      "bearer",
      "tok",
      buildStreamHeaders({ Accept: "text/event-stream", Authorization: "Bearer stale" }, E1 + ":7"),
    );
    expect(composed).toEqual({
      Accept: "text/event-stream",
      "Last-Event-ID": E1 + ":7",
      Authorization: "Bearer tok",
    });
    expect(
      buildStreamHeaders(buildAuthHeaders("bearer", "tok", { Accept: "text/event-stream" }), E1 + ":7"),
    ).toEqual(composed);
    expect(
      buildStreamHeaders(
        buildAuthHeaders("tailscale", "tok", { Accept: "text/event-stream" }),
        E1 + ":7",
      ),
    ).toEqual({ Accept: "text/event-stream", "Last-Event-ID": E1 + ":7" });
  });

  it("plans selection, offline preservation and halted-stream actions", () => {
    expect(isSessionOnline({ connected: true, run_state: "idle" })).toBe(true);
    expect(isSessionOnline({ connected: true, run_state: "running" })).toBe(true);
    expect(isSessionOnline({ connected: true, run_state: "waiting_ask" })).toBe(true);
    expect(isSessionOnline({ connected: true, run_state: "offline" })).toBe(false);
    expect(isSessionOnline({ connected: false, run_state: "idle" })).toBe(false);
    expect(isSessionOnline({ run_state: "idle" })).toBe(false);
    expect(isSessionOnline(null)).toBe(false);
    expect(isSessionOnline(undefined)).toBe(false);

    const aOnline = { hub_session_id: "hs_a", connected: true, run_state: "idle" };
    const bOnline = { hub_session_id: "hs_b", connected: true, run_state: "running" };
    const aOffline = { hub_session_id: "hs_a", connected: false, run_state: "offline" };
    const bOffline = { hub_session_id: "hs_b", connected: true, run_state: "offline" };

    expect(planSelection([], null, false)).toEqual({
      selectedId: null,
      session: null,
      changed: false,
      action: "clear",
    });
    expect(planSelection([], "hs_a", true)).toEqual({
      selectedId: null,
      session: null,
      changed: true,
      action: "clear",
    });
    const keep = planSelection([aOnline, bOnline], "hs_a", true);
    expect(keep).toEqual({ selectedId: "hs_a", session: aOnline, changed: false, action: "keep" });
    expect(planSelection([aOnline], "hs_a", false)).toEqual({
      selectedId: "hs_a",
      session: aOnline,
      changed: false,
      action: "start",
    });
    expect(planSelection([aOffline, bOnline], "hs_a", true)).toEqual({
      selectedId: "hs_a",
      session: aOffline,
      changed: false,
      action: "offline",
    });
    expect(planSelection([aOffline, bOnline], "hs_a", false)).toEqual({
      selectedId: "hs_a",
      session: aOffline,
      changed: false,
      action: "offline",
    });
    expect(planSelection([aOffline, bOnline], "hs_missing", true)).toEqual({
      selectedId: "hs_b",
      session: bOnline,
      changed: true,
      action: "start",
    });
    expect(planSelection([aOffline, bOnline], null, true)).toEqual({
      selectedId: "hs_b",
      session: bOnline,
      changed: true,
      action: "start",
    });
    expect(planSelection([aOffline, bOffline], "hs_missing", true)).toEqual({
      selectedId: "hs_a",
      session: aOffline,
      changed: true,
      action: "offline",
    });
    expect(planSelection([aOffline], null, false)).toEqual({
      selectedId: "hs_a",
      session: aOffline,
      changed: true,
      action: "offline",
    });
    expect(planSelection([aOnline, bOnline], "hs_a", true, "hs_a")).toEqual({
      selectedId: "hs_a",
      session: aOnline,
      changed: false,
      action: "halted",
    });
    expect(planSelection([aOnline, bOnline], "hs_a", false, "hs_a").action).toBe("halted");
    expect(planSelection([aOnline, bOnline], "hs_a", false, "hs_b").action).toBe("start");
    expect(planSelection([aOffline, bOnline], "hs_missing", true, "hs_missing")).toEqual({
      selectedId: "hs_b",
      session: bOnline,
      changed: true,
      action: "start",
    });
    expect(planSelection([aOffline], "hs_a", false, "hs_a").action).toBe("offline");
  });

  it("opens a waiting session first and never leaves the selected one", () => {
    const idle = { hub_session_id: "hs_idle", connected: true, run_state: "idle" };
    const waiting = {
      hub_session_id: "hs_wait",
      connected: true,
      run_state: "waiting_ask",
    };
    const waiting2 = {
      hub_session_id: "hs_wait2",
      connected: true,
      run_state: "waiting_ask",
    };
    const waitingOffline = {
      hub_session_id: "hs_gone",
      connected: false,
      run_state: "waiting_ask",
    };

    const plan = planSelection([idle, waiting, waiting2], null, true);
    expect(plan.selectedId).toBe("hs_wait");
    expect(plan.action).toBe("start");

    // Among waiting sessions the order they already have decides.
    expect(planSelection([waiting2, waiting], null, true).selectedId).toBe(
      "hs_wait2",
    );

    // A waiting session the page cannot talk to is not preferred.
    expect(planSelection([waitingOffline, idle], null, true).selectedId).toBe(
      "hs_idle",
    );

    // Neither is a child's: the page can only view those, never answer them.
    const waitingChild = {
      hub_session_id: "hs_child",
      connected: true,
      run_state: "waiting_ask",
      parent_hub_session_id: "hs_parent",
    };
    expect(planSelection([waitingChild, idle], null, true).selectedId).toBe(
      "hs_idle",
    );

    // The selected session is never left for a waiting one.
    const keep = planSelection([waiting, idle], "hs_idle", true);
    expect(keep.selectedId).toBe("hs_idle");
    expect(keep.changed).toBe(false);
  });

  it("opens a session of its own rather than a sub-agent when one exists", () => {
    // A running sub-agent can stand first in the server's list; a page with
    // nothing selected still opens a session of its own.
    const child = {
      hub_session_id: "hc_child",
      connected: true,
      run_state: "running",
      parent_hub_session_id: "hs_parent",
    };
    const parent = {
      hub_session_id: "hs_parent",
      connected: true,
      run_state: "idle",
    };
    expect(planSelection([child, parent], null, true).selectedId).toBe("hs_parent");
    // With no session of its own to open, the sub-agent is what is left.
    expect(planSelection([child], null, true).selectedId).toBe("hc_child");
  });

  it("classifies stream HTTP statuses and clears cursors", () => {
    expect(streamHttpAction(401)).toBe("unauthorized");
    expect(streamHttpAction(404)).toBe("gone");
    for (const status of [400, 403, 405, 409, 410, 422, 499]) {
      expect(streamHttpAction(status), `status ${status}`).toBe("fatal");
    }
    for (const status of [408, 429, 500, 502, 503, 504, 0, 200]) {
      expect(streamHttpAction(status), `status ${status}`).toBe("retry");
    }
    const cursorState = { streamEpoch: E1, lastSeq: 7, lastEventId: E1 + ":7" };
    expect(clearStreamCursor(cursorState)).toBe(cursorState);
    expect(cursorState).toEqual({ streamEpoch: "", lastSeq: 0, lastEventId: null });
  });
});

describe("stream core parser and envelope filter", () => {
  it("parses partial chunks, UTF-8, CRLF, multi-line data, comments and controls", () => {
    const twoEvents = bytes('data: {"seq":1}\n\ndata: {"seq":2}\n\n');
    const smallChunks = [];
    for (let i = 0; i < twoEvents.length; i += 3) {
      smallChunks.push(twoEvents.slice(i, i + 3));
    }
    expect(collect(smallChunks)).toEqual([
      { id: null, event: "message", data: '{"seq":1}' },
      { id: null, event: "message", data: '{"seq":2}' },
    ]);

    const utf8Chunks = [];
    const utf8Bytes = bytes('data: {"seq":1,"text":"café 🚀"}\n\n');
    for (let i = 0; i < utf8Bytes.length; i += 1) {
      utf8Chunks.push(utf8Bytes.slice(i, i + 1));
    }
    expect(collect(utf8Chunks)).toEqual([
      { id: null, event: "message", data: '{"seq":1,"text":"café 🚀"}' },
    ]);

    expect(collect([bytes('data: {"seq":1}\r\n\r\n')])).toEqual([
      { id: null, event: "message", data: '{"seq":1}' },
    ]);
    expect(
      collect([bytes(": keepalive\nid: " + E1 + ":7\nevent: message\ndata: line1\ndata: line2\n\n")]),
    ).toEqual([{ id: E1 + ":7", event: "message", data: "line1\nline2" }]);
    expect(
      collect([
        bytes(
          'event: hrdr-control\ndata: {"type":"gap","stream_epoch":"' +
            E1 +
            '","from_seq":2,"to_seq":4}\n\n',
        ),
      ]),
    ).toEqual([
      {
        id: null,
        event: "hrdr-control",
        data: '{"type":"gap","stream_epoch":"' + E1 + '","from_seq":2,"to_seq":4}',
      },
    ]);
    expect(collect([bytes("data: tail")])).toEqual([
      { id: null, event: "message", data: "tail" },
    ]);
    expect(collect([bytes("data: tail\n")])).toEqual([
      { id: null, event: "message", data: "tail" },
    ]);
  });

  it("filters malformed envelopes, dedupes epochs and stores the SSE id only when it matches", () => {
    const state = newState();
    const rendered = [];
    const render = (ev) => rendered.push(ev.kind);
    expect(applyStreamEnvelope("{not json", state, render)).toBe(false);
    expect(state.lastSeq).toBe(0);
    expect(rendered).toEqual([]);

    for (const raw of [
      "null",
      "42",
      '"text"',
      "true",
      "[]",
      "{}",
      '{"seq":1,"event":{"kind":"no-epoch"}}',
      '{"stream_epoch":"' + E1 + '","event":{"kind":"no-seq"}}',
      '{"stream_epoch":"' + E1 + '","seq":0,"event":{"kind":"zero"}}',
      '{"stream_epoch":"' + E1 + '","seq":2.5,"event":{"kind":"float"}}',
    ]) {
      expect(applyStreamEnvelope(raw, state, render), raw).toBe(false);
    }
    expect(state.lastSeq).toBe(0);
    expect(rendered).toEqual([]);

    const floatState = newState();
    expect(applyStreamEnvelope(envJson(E1, 1.5, "float"), floatState, render, E1 + ":1")).toBe(
      false,
    );
    expect(floatState.lastSeq).toBe(0);
    expect(floatState.lastEventId).toBeNull();
    expect(rendered).toEqual([]);

    expect(applyStreamEnvelope(envJson(E1, 2, "one"), state, render, E1 + ":2")).toBe(true);
    expect(state).toEqual({ streamEpoch: E1, lastSeq: 2, lastEventId: E1 + ":2" });
    expect(applyStreamEnvelope(envJson(E1, 2, "dup"), state, render, E1 + ":2")).toBe(false);
    expect(applyStreamEnvelope(envJson(E1, 1, "old"), state, render, E1 + ":1")).toBe(false);
    expect(applyStreamEnvelope(envJson(E1, 3, "three"), state, render, E1 + ":3")).toBe(true);
    expect(state.lastSeq).toBe(3);
    expect(state.lastEventId).toBe(E1 + ":3");
    expect(applyStreamEnvelope(envJson(E2, 1, "epoch2-one"), state, render, E2 + ":1")).toBe(true);
    expect(state.streamEpoch).toBe(E2);
    expect(state.lastSeq).toBe(1);
    expect(state.lastEventId).toBe(E2 + ":1");
    expect(applyStreamEnvelope(envJson(E2, 2, "epoch2-two"), state, render, "bogus")).toBe(true);
    expect(state.lastEventId).toBe(E2 + ":2");

    const mismatchState = newState();
    expect(applyStreamEnvelope(envJson(E1, 1, "mismatch-1"), mismatchState, render, E1 + ":9")).toBe(
      true,
    );
    expect(mismatchState.lastEventId).toBe(E1 + ":1");
    expect(applyStreamEnvelope(envJson(E1, 2, "mismatch-2"), mismatchState, render, E2 + ":2")).toBe(
      true,
    );
    expect(mismatchState.lastEventId).toBe(E1 + ":2");
    rendered.pop();
    rendered.pop();
    expect(applyStreamEnvelope(envJson(E1, 4, "four"), state, render, E1 + ":4")).toBe(true);
    expect(state.lastSeq).toBe(4);
    expect(rendered).toEqual(["one", "three", "epoch2-one", "epoch2-two", "four"]);
  });

  it("applies gap and reset controls strictly", () => {
    const state = { streamEpoch: E1, lastSeq: 4, lastEventId: E1 + ":4" };
    const beforeGap = state.lastEventId;
    const gap = applyStreamControl(
      JSON.stringify({
        type: "gap",
        stream_epoch: E1,
        from_seq: 5,
        to_seq: 9,
        oldest_seq: 10,
        latest_seq: 12,
      }),
      state,
    );
    expect(gap).toEqual({ type: "gap", missed: 5, message: "missed 5 events" });
    expect(state.lastSeq).toBe(4);
    expect(state.lastEventId).toBe(beforeGap);
    expect(state.streamEpoch).toBe(E1);

    const reset = applyStreamControl(
      JSON.stringify({ type: "reset", stream_epoch: E2, oldest_seq: 1, latest_seq: 4 }),
      state,
    );
    expect(reset.type).toBe("reset");
    expect(reset.message).toContain("1-4");
    expect(reset.message).not.toContain("beginning");
    expect(state).toEqual({ streamEpoch: E2, lastSeq: 0, lastEventId: null });
    expect(applyStreamEnvelope(envJson(E2, 1, "after-reset"), state, () => {}, E2 + ":1")).toBe(
      true,
    );
    expect(state).toEqual({ streamEpoch: E2, lastSeq: 1, lastEventId: E2 + ":1" });

    expect(
      applyStreamControl(
        JSON.stringify({ type: "reset", stream_epoch: E1, oldest_seq: null, latest_seq: null }),
        newState(),
      ).message,
    ).toBe("stream reset; replaying from the beginning");
    const resetLatestOnly = applyStreamControl(
      JSON.stringify({ type: "reset", stream_epoch: E1, oldest_seq: null, latest_seq: 4 }),
      newState(),
    );
    expect(resetLatestOnly.message).toContain("4");
    expect(resetLatestOnly.message).not.toContain("beginning");

    for (const raw of [
      "{not json",
      "null",
      "[]",
      "{}",
      '{"type":"gap","from_seq":1,"to_seq":2}',
      '{"type":"gap","stream_epoch":"' + E1 + '","from_seq":5,"to_seq":4}',
      '{"type":"gap","stream_epoch":"' + E1 + '","from_seq":"1","to_seq":"2"}',
      '{"type":"gap","stream_epoch":"' + E1 + '","from_seq":1.5,"to_seq":2}',
      '{"type":"gap","stream_epoch":"' + E1 + '","from_seq":0,"to_seq":2}',
      '{"type":"reset"}',
      '{"type":"reset","stream_epoch":"' + E1 + '","oldest_seq":"bad"}',
      '{"type":"reset","stream_epoch":"' + E1 + '","oldest_seq":"1"}',
      '{"type":"other","stream_epoch":"' + E1 + '"}',
    ]) {
      expect(applyStreamControl(raw, newState()), `control accepted: ${raw}`).toBeNull();
    }
  });

  it("parses cursors strictly and keeps reconnect backoff bounded", () => {
    expect(parseStreamCursor(E1 + ":7")).toEqual({ stream_epoch: E1, seq: 7 });
    for (const invalid of [
      null,
      undefined,
      "",
      E1 + ":0",
      E1 + ":07",
      E1 + ":+1",
      E1 + ":abc",
      E1,
      "abc:1",
      E1.toUpperCase() + ":1",
      "0123456789abcdef0123456789abcdef0:1",
    ]) {
      expect(parseStreamCursor(invalid), `cursor accepted: ${String(invalid)}`).toBeNull();
    }
    const baseHeaders = { Accept: "text/event-stream" };
    const resumedHeaders = buildStreamHeaders(baseHeaders, E1 + ":7");
    expect(resumedHeaders).toEqual({ Accept: "text/event-stream", "Last-Event-ID": E1 + ":7" });
    expect(baseHeaders["Last-Event-ID"]).toBeUndefined();
    expect(buildStreamHeaders(baseHeaders, null)).toEqual(baseHeaders);
    expect(buildStreamHeaders(baseHeaders, "bogus")).toEqual(baseHeaders);

    expect(STREAM_RETRY_INITIAL_MS).toBe(1000);
    expect(STREAM_RETRY_MAX_MS).toBe(30000);
    expect(computeRetryDelay(0)).toBe(1000);
    expect(nextRetryState(0, false)).toEqual({ delay_ms: 1000, next_attempt: 1 });
    expect(nextRetryState(1, false)).toEqual({ delay_ms: 2000, next_attempt: 2 });
    expect(nextRetryState(5, false)).toEqual({ delay_ms: 30000, next_attempt: 6 });
    expect(nextRetryState(10, false)).toEqual({ delay_ms: 30000, next_attempt: 11 });
    expect(nextRetryState(7, true)).toEqual({ delay_ms: 1000, next_attempt: 1 });
  });

  it("applies session state transitions and ask replies", () => {
    const sess = { run_state: "idle", connected: true };
    expect(applySessionEvent(sess, { kind: "turn_start" })).toBe(true);
    expect(sess.run_state).toBe("running");
    expect(applySessionEvent(sess, { kind: "turn_start" })).toBe(false);
    expect(sess.run_state).toBe("running");
    expect(applySessionEvent(sess, { kind: "status_update", run_state: "waiting_ask" })).toBe(true);
    expect(sess.run_state).toBe("waiting_ask");
    expect(applySessionEvent(sess, { kind: "status_update", run_state: "waiting_ask" })).toBe(false);
    expect(applySessionEvent(sess, { kind: "status_update", run_state: "idle" })).toBe(true);
    expect(sess.run_state).toBe("idle");
    expect(
      applySessionEvent(sess, { kind: "ask_prompt", request_id: "r", question: "q", options: [] }),
    ).toBe(true);
    expect(sess.run_state).toBe("waiting_ask");
    expect(applySessionEvent(sess, { kind: "turn_end" })).toBe(true);
    expect(sess.run_state).toBe("idle");
    expect(applySessionEvent(sess, { kind: "turn_end" })).toBe(false);

    const offline = { run_state: "offline", connected: false };
    expect(applySessionEvent(offline, { kind: "turn_end" })).toBe(false);
    expect(offline.run_state).toBe("offline");
    const disconnected = { run_state: "running", connected: false };
    expect(applySessionEvent(disconnected, { kind: "turn_end" })).toBe(false);
    expect(disconnected.run_state).toBe("running");
    for (const [target, ev] of [
      [null, { kind: "turn_start" }],
      [sess, null],
      [sess, "turn_start"],
      [sess, { kind: "unknown" }],
      [sess, { kind: "status_update" }],
      [sess, { kind: "status_update", run_state: 42 }],
      [sess, { kind: "status_update", run_state: "" }],
    ]) {
      expect(applySessionEvent(target, ev), JSON.stringify(ev)).toBe(false);
    }

    const replySessions = [{ hub_session_id: "hs_reply", run_state: "waiting_ask" }];
    expect(applyAskReplyResult(replySessions, "hs_reply", true)).toBe(true);
    expect(replySessions[0].run_state).toBe("running");
    expect(applyAskReplyResult(replySessions, "hs_reply", true)).toBe(false);
    const failedReplySessions = [{ hub_session_id: "hs_fail", run_state: "waiting_ask" }];
    expect(applyAskReplyResult(failedReplySessions, "hs_fail", false)).toBe(false);
    expect(failedReplySessions[0].run_state).toBe("waiting_ask");
    expect(applyAskReplyResult(failedReplySessions, "missing", true)).toBe(false);
    expect(applyAskReplyResult(null, "hs_fail", true)).toBe(false);
  });
});

describe("session refresh controller", () => {
  it("coalesces refreshes onto one in-flight fetch and reruns once", async () => {
    const coalesceFirst = deferred();
    const coalesceSecond = deferred();
    const coalesceApplied = [];
    let coalesceFetches = 0;
    const coalescer = createSessionRefreshController(
      () => {
        coalesceFetches += 1;
        return coalesceFetches === 1 ? coalesceFirst.promise : coalesceSecond.promise;
      },
      (list) => coalesceApplied.push(list),
      () => {
        throw new Error("coalesced refresh must not fail");
      },
    );
    const firstRun = coalescer.refresh();
    const secondCall = coalescer.refresh();
    await tick();
    expect(coalesceFetches).toBe(1);
    coalesceFirst.resolve([{ hub_session_id: "hs_c", run_state: "running" }]);
    await tick();
    await tick();
    expect(coalesceFetches).toBe(2);
    coalesceSecond.resolve([{ hub_session_id: "hs_c", run_state: "idle" }]);
    await firstRun;
    await secondCall;
    expect(coalesceApplied).toHaveLength(2);
    expect(coalesceApplied[1][0].run_state).toBe("idle");
  });

  it("discards stale completions after invalidation and reports failures once", async () => {
    const staleFirst = deferred();
    const staleSecond = deferred();
    const staleApplied = [];
    let staleFetches = 0;
    const staleCoordinator = createSessionRefreshController(
      () => {
        staleFetches += 1;
        return staleFetches === 1 ? staleFirst.promise : staleSecond.promise;
      },
      (list) => staleApplied.push(list),
      () => {
        throw new Error("stale refresh must not fail");
      },
    );
    const localSessions = [{ hub_session_id: "hs_s", run_state: "waiting_ask" }];
    const staleRun = staleCoordinator.refresh();
    await tick();
    expect(staleFetches).toBe(1);
    localSessions[0].run_state = "running";
    staleCoordinator.invalidate();
    staleFirst.resolve([{ hub_session_id: "hs_s", run_state: "waiting_ask" }]);
    await tick();
    await tick();
    expect(staleApplied).toHaveLength(0);
    expect(localSessions[0].run_state).toBe("running");
    expect(staleFetches).toBe(2);
    staleSecond.resolve([{ hub_session_id: "hs_s", run_state: "running" }]);
    await staleRun;
    expect(staleApplied).toHaveLength(1);
    expect(staleApplied[0][0].run_state).toBe("running");

    let failingFetches = 0;
    const failingErrors = [];
    const failing = createSessionRefreshController(
      async () => {
        failingFetches += 1;
        throw new Error("boom");
      },
      () => {
        throw new Error("failed refresh must not apply");
      },
      (err) => failingErrors.push(err.message),
    );
    await failing.refresh();
    expect(failingFetches).toBe(1);
    expect(failingErrors).toEqual(["boom"]);
  });
});

describe("failedTurnNote", () => {
  it("knows the note by the words the session begins it with", () => {
    // The session's copy is checked against the same words in src/hub/protocol.rs.
    expect(FAILED_TURN_NOTE_PREFIX).toBe("failed turn:");
    const detail = "failed turn: next try 14:32 (UTC+08:00)";
    expect(failedTurnNote({ kind: "status_update", run_state: "idle", detail })).toBe(detail);
  });

  it("takes no other status and no other event for it", () => {
    for (const ev of [
      { kind: "status_update", run_state: "idle" },
      { kind: "status_update", run_state: "idle", detail: "a failed turn: x" },
      { kind: "status_update", run_state: "idle", detail: 5 },
      { kind: "notice", detail: "failed turn: next try 14:32" },
      null,
    ]) {
      expect(failedTurnNote(ev)).toBe("");
    }
  });
});

describe("ask card settling", () => {
  const ask = (requestId, fields = {}) => ({
    type: "ask",
    requestId,
    status: "",
    pending: false,
    outcome: null,
    ...fields,
  });

  it("keeps only the latest ask open while the run state waits for an answer", () => {
    const items = [ask("q1"), { type: "notice", text: "n" }, ask("q2")];
    expect(settleAskCards(items, "waiting_ask", "stream")).toBe(true);
    expect(items[0]).toMatchObject({ outcome: "gone", status: "No longer open" });
    expect(items[2]).toMatchObject({ outcome: null, status: "" });
    // Settling again with the same state changes nothing.
    expect(settleAskCards(items, "waiting_ask", "stream")).toBe(false);
  });

  it("closes the latest ask once the run state moves on", () => {
    const answeredElsewhere = [ask("q1")];
    expect(settleAskCards(answeredElsewhere, "running", "stream")).toBe(true);
    expect(answeredElsewhere[0]).toMatchObject({
      outcome: "elsewhere",
      status: "Answered elsewhere",
    });

    const noLongerOpen = [ask("q1")];
    expect(settleAskCards(noLongerOpen, "idle", "stream")).toBe(true);
    expect(noLongerOpen[0]).toMatchObject({
      outcome: "gone",
      status: "No longer open",
    });
  });

  it("never overwrites a card answered on this page", () => {
    const items = [
      ask("q1", { outcome: "here", status: "Answered here: A" }),
      ask("q2"),
    ];
    expect(settleAskCards(items, "running", "stream")).toBe(true);
    expect(items[0]).toMatchObject({ outcome: "here", status: "Answered here: A" });
    expect(items[1]).toMatchObject({ outcome: "elsewhere" });
    expect(settleAskCards(items, "idle", "stream")).toBe(false);
    expect(items[0]).toMatchObject({ outcome: "here", status: "Answered here: A" });
  });

  it("leaves every card as it is while the state is unknown", () => {
    for (const state of ["offline", "", "connecting"]) {
      const items = [
        ask("q1", { outcome: "gone", status: "No longer open" }),
        ask("q2"),
      ];
      expect(settleAskCards(items, state, "list"), state).toBe(false);
      expect(items[0]).toMatchObject({ outcome: "gone", status: "No longer open" });
      expect(items[1]).toMatchObject({ outcome: null, status: "" });
    }
  });

  it("leaves a card whose reply is on its way alone", () => {
    const items = [ask("q1", { pending: true, status: "Sending reply…" })];
    expect(settleAskCards(items, "running", "list")).toBe(false);
    expect(settleAskCards(items, "idle", "list")).toBe(false);
    // Even a newer question does not take a card its reply is still heading
    // for.
    items.push(ask("q2"));
    expect(settleAskCards(items, "waiting_ask", "stream")).toBe(false);
    expect(items[0]).toMatchObject({
      pending: true,
      outcome: null,
      status: "Sending reply…",
    });
  });

  it("reopens a state-closed card while it is still the latest question", () => {
    for (const outcome of ["elsewhere", "gone"]) {
      const items = [ask("q1", { outcome, status: "Answered elsewhere" })];
      expect(settleAskCards(items, "waiting_ask", "list"), outcome).toBe(true);
      expect(items[0]).toMatchObject({ outcome: null, status: "" });
      expect(settleAskCards(items, "waiting_ask", "list"), outcome).toBe(false);
    }
  });

  it("keeps a stream-closed card closed through waiting_ask from either source", () => {
    const items = [ask("q1")];
    expect(settleAskCards(items, "running", "stream")).toBe(true);
    expect(items[0]).toMatchObject({ outcome: "elsewhere", final: true });
    // The stream's close is final: neither a `waiting_ask` from the stream
    // nor one from the stale list reopens it.
    expect(settleAskCards(items, "waiting_ask", "stream")).toBe(false);
    expect(settleAskCards(items, "waiting_ask", "list")).toBe(false);
    expect(items[0]).toMatchObject({
      outcome: "elsewhere",
      status: "Answered elsewhere",
    });
  });

  it("derives the label from the outcome", () => {
    expect(askOutcomeLabel("here", "A")).toBe("Answered here: A");
    expect(askOutcomeLabel("here", "Chat about it")).toBe(
      "Answered here: Chat about it",
    );
    expect(askOutcomeLabel("elsewhere")).toBe("Answered elsewhere");
    expect(askOutcomeLabel("gone")).toBe("No longer open");
    expect(askOutcomeLabel(null)).toBe("");
  });
});
