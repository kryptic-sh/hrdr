import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import App from "../src/App.svelte";
import {
  E1,
  E2,
  authResponse,
  capturePollTimer,
  controlFrame,
  hangingStreamResponse,
  installFetch,
  jsonResponse,
  makeSession,
  sseFrame,
  sseResponse,
} from "./helpers.js";

function streamOnceThenHang(frames) {
  let calls = 0;
  return () => {
    calls += 1;
    if (calls === 1) return sseResponse(frames);
    return hangingStreamResponse();
  };
}

describe("Svelte hub PWA stream rendering and actions", () => {
  it("renders reasoning, assistant text, tool cards, notices, asks and usage from SSE", async () => {
    const pollTimer = capturePollTimer();
    const requests = [];
    const stream = streamOnceThenHang([
      sseFrame(1, "turn_start"),
      sseFrame(2, "reasoning_delta", { text: "plan" }),
      sseFrame(3, "text_delta", { text: "Hello " }),
      sseFrame(4, "text_delta", { text: "world" }),
      sseFrame(5, "tool_start", { id: "t1", name: "read", args: '{"path":"x"}' }),
      sseFrame(6, "tool_output", { id: "t1", chunk: "line1\n" }),
      sseFrame(7, "tool_output", { id: "t1", chunk: "line2" }),
      sseFrame(8, "tool_end", { id: "t1", name: "read", ok: true, result: "contents" }),
      sseFrame(9, "notice", { message: "heads up" }),
      sseFrame(10, "ask_prompt", {
        request_id: "req1",
        question: "Pick one",
        options: ["A", "B"],
      }),
      sseFrame(11, "status_update", { run_state: "waiting_ask", detail: "awaiting" }),
      sseFrame(12, "usage", {
        prompt_tokens: 10,
        completion_tokens: 5,
        cost_usd: 0.01234,
        session_cost_usd: 0.5,
      }),
    ]);
    let sessionFetches = 0;
    installFetch((path, init) => {
      requests.push({ path, init });
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        sessionFetches += 1;
        return jsonResponse([
          makeSession({ run_state: sessionFetches === 1 ? "idle" : "waiting_ask" }),
        ]);
      }
      if (path === "/api/sessions/hs_a/stream") return stream();
      if (path === "/api/sessions/hs_a/ask/req1") return jsonResponse({ ok: true });
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(pollTimer.pollFn).not.toBeNull());
    await waitFor(() =>
      expect(
        screen.getByText("in: 10 · out: 5 · turn: $0.0123 · session: $0.5000"),
      ).toBeInTheDocument(),
    );
    await waitFor(() =>
      expect(
        requests.filter((request) => request.path === "/api/sessions").length,
      ).toBe(2),
    );
    expect(screen.getByText("Status (waiting_ask): awaiting")).toBeInTheDocument();
    expect(screen.getByText("Hello world")).toBeInTheDocument();
    expect(screen.getByText("plan")).toBeInTheDocument();
    expect(screen.getByText("read")).toBeInTheDocument();
    expect(screen.getAllByText("Args").length).toBeGreaterThanOrEqual(1);
    expect(screen.getByText('{"path":"x"}')).toBeInTheDocument();
    expect(screen.getByText("Output")).toBeInTheDocument();
    expect(screen.getByText(/line1\s+line2/)).toBeInTheDocument();
    expect(screen.getByText("Result")).toBeInTheDocument();
    expect(screen.getByText("contents")).toBeInTheDocument();
    expect(document.querySelector(".tool-badge")).toHaveTextContent("ok");
    expect(screen.getByText("heads up")).toBeInTheDocument();
    expect(screen.getByText("Pick one")).toBeInTheDocument();
    expect(document.querySelector("#active-sub")).toHaveTextContent("waiting_ask");
    expect(document.querySelector("#active-dot")).toHaveClass("status-waiting_ask");

    const askButton = screen.getByRole("button", { name: "1. A" });
    await fireEvent.click(askButton);
    await waitFor(() =>
      expect(document.querySelector(".interactive-status")).toHaveTextContent(
        "Selected option #1",
      ),
    );
    const askRequest = requests.find((r) => r.path === "/api/sessions/hs_a/ask/req1");
    expect(askRequest.init.method).toBe("POST");
    expect(askRequest.init.headers["Content-Type"]).toBe("application/json");
    expect(JSON.parse(askRequest.init.body)).toEqual({ option: 0, chat_about_it: false });
    expect(askButton).toBeDisabled();
    await waitFor(() =>
      expect(document.querySelector("#active-sub")).toHaveTextContent("running"),
    );
    expect(document.querySelector("#cancel-btn")).not.toHaveAttribute("hidden");
    expect(document.querySelector("#steer-toggle")).toBeChecked();
    expect(screen.getByRole("button", { name: "Steer" })).toBeInTheDocument();
    expect(document.querySelector(".session-state-pill")).toHaveTextContent("running");
  });

  it("does not refresh sessions immediately after a successful ask reply", async () => {
    let sessionFetches = 0;
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        sessionFetches += 1;
        return jsonResponse([makeSession({ run_state: "waiting_ask" })]);
      }
      if (path === "/api/sessions/hs_a/stream") {
        return sseResponse([
          sseFrame(1, "ask_prompt", {
            request_id: "req-ok",
            question: "Pick",
            options: ["A"],
          }),
        ]);
      }
      if (path === "/api/sessions/hs_a/ask/req-ok") return jsonResponse({ ok: true });
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("Pick")).toBeInTheDocument());
    const before = sessionFetches;
    await fireEvent.click(screen.getByRole("button", { name: "1. A" }));
    await waitFor(() =>
      expect(document.querySelector(".interactive-status")).toHaveTextContent(
        "Selected option #1",
      ),
    );
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(sessionFetches).toBe(before);
  });

  it("leaves session state and ask buttons usable when an ask reply fails", async () => {
    const requestBodies = [];
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") {
        return sseResponse([
          sseFrame(1, "ask_prompt", {
            request_id: "req-fail",
            question: "Pick",
            options: ["A"],
          }),
        ]);
      }
      if (path === "/api/sessions/hs_a/ask/req-fail") {
        requestBodies.push(JSON.parse(init.body));
        return jsonResponse({ ok: false, error: "nope" });
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("Pick")).toBeInTheDocument());
    expect(document.querySelector("#active-sub")).toHaveTextContent("waiting_ask");
    const chatButton = screen.getByRole("button", { name: "Chat about it" });
    await fireEvent.click(chatButton);
    await waitFor(() =>
      expect(document.querySelector(".interactive-status")).toHaveTextContent("Failed: nope"),
    );
    expect(requestBodies).toEqual([{ option: null, chat_about_it: true }]);
    expect(chatButton).not.toBeDisabled();
    expect(screen.getByRole("button", { name: "1. A" })).not.toBeDisabled();
    expect(document.querySelector("#active-sub")).toHaveTextContent("waiting_ask");
    expect(document.querySelector("#cancel-btn")).toHaveAttribute("hidden");
  });

  it("sends prompts, steers running turns, clears input and reports cancel failures", async () => {
    const requests = [];
    installFetch((path, init) => {
      requests.push({ path, init });
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        return jsonResponse([makeSession({ run_state: "running" })]);
      }
      if (path === "/api/sessions/hs_a/stream") return hangingStreamResponse();
      if (path === "/api/sessions/hs_a/prompt") return jsonResponse({ ok: true });
      if (path === "/api/sessions/hs_a/cancel") {
        return jsonResponse({ ok: false, error: "nope" });
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(document.querySelector("#cancel-btn")).not.toHaveAttribute("hidden"),
    );
    expect(document.querySelector("#steer-toggle")).toBeChecked();
    const promptInput = document.querySelector("#prompt-input");
    await fireEvent.input(promptInput, { target: { value: "steer me" } });
    await fireEvent.click(screen.getByRole("button", { name: "Steer" }));
    await waitFor(() =>
      expect(screen.getByText("[steer] steer me")).toBeInTheDocument(),
    );
    const promptRequest = requests.find((r) => r.path === "/api/sessions/hs_a/prompt");
    expect(promptRequest.init.method).toBe("POST");
    expect(promptRequest.init.headers["Content-Type"]).toBe("application/json");
    expect(JSON.parse(promptRequest.init.body)).toEqual({
      text: "steer me",
      steer: true,
    });
    expect(promptInput.value).toBe("");

    await fireEvent.click(document.querySelector("#cancel-btn"));
    await waitFor(() =>
      expect(document.querySelector("#toast")).toHaveTextContent("Cancel failed: nope"),
    );
    const cancelRequest = requests.find((r) => r.path === "/api/sessions/hs_a/cancel");
    expect(cancelRequest.init.method).toBe("POST");
    expect(document.querySelector("#cancel-btn")).not.toBeDisabled();
  });

  it("rejects prompt submission for an offline session with a toast", async () => {
    const promptRequests = [];
    let releaseStream;
    const streamPromise = new Promise((resolve) => {
      releaseStream = resolve;
    });
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") {
        return streamPromise.then(() =>
          sseResponse([
            sseFrame(1, "status_update", { run_state: "offline", detail: "went away" }),
          ]),
        );
      }
      if (path === "/api/sessions/hs_a/prompt") {
        promptRequests.push(init);
        return jsonResponse({ ok: true });
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(document.querySelector("#prompt-input")).not.toBeDisabled(),
    );
    const promptInput = document.querySelector("#prompt-input");
    promptInput.value = "offline message";
    await fireEvent.input(promptInput);
    expect(promptInput.value).toBe("offline message");
    releaseStream();
    await waitFor(() =>
      expect(document.querySelector("#prompt-input")).toBeDisabled(),
    );
    await fireEvent.submit(document.querySelector("#composer-form"));
    await waitFor(() =>
      expect(document.querySelector("#toast")).toHaveTextContent(
        "Session is offline; prompt not sent.",
      ),
    );
    expect(promptRequests).toHaveLength(0);
  });

  it("preserves the transcript and cursor across offline/online events", async () => {
    const streamHeaders = [];
    let streamCalls = 0;
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        streamHeaders.push(Object.assign({}, init.headers || {}));
        if (streamCalls === 1) {
          return sseResponse([sseFrame(1, "text_delta", { text: "before offline" })]);
        }
        return hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(screen.getByText("before offline")).toBeInTheDocument(),
    );
    window.dispatchEvent(new Event("offline"));
    await waitFor(() =>
      expect(document.querySelector("#stream-badge")).toHaveTextContent("Offline"),
    );
    expect(document.querySelector('[data-kind="offline"]')).toHaveTextContent(
      "This browser is offline. The transcript is preserved and the stream will resume when the connection returns.",
    );
    expect(screen.getByText("before offline")).toBeInTheDocument();

    window.dispatchEvent(new Event("online"));
    await waitFor(() => expect(streamCalls).toBeGreaterThanOrEqual(2));
    expect(streamHeaders[1]["Last-Event-ID"]).toBe(E1 + ":1");
    await waitFor(() =>
      expect(document.querySelector('[data-kind="offline"]')).toBeNull(),
    );
    expect(screen.getByText("before offline")).toBeInTheDocument();
  });

  it("clears the transcript and cursor when switching sessions", async () => {
    const streamHeaders = {};
    const sessions = [
      makeSession({ hub_session_id: "hs_a", session_name: "alpha" }),
      makeSession({
        hub_session_id: "hs_b",
        session_id: "sess-b",
        session_name: "beta",
        run_state: "idle",
      }),
    ];
    let alphaCalls = 0;
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse(sessions);
      if (path === "/api/sessions/hs_a/stream") {
        alphaCalls += 1;
        streamHeaders["hs_a:" + alphaCalls] = Object.assign({}, init.headers || {});
        if (alphaCalls === 1) {
          return sseResponse([sseFrame(1, "text_delta", { text: "alpha text" })]);
        }
        return hangingStreamResponse();
      }
      if (path === "/api/sessions/hs_b/stream") {
        streamHeaders["hs_b:" + Object.keys(streamHeaders).length] = Object.assign(
          {},
          init.headers || {},
        );
        return hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("alpha text")).toBeInTheDocument());
    const alphaButton = screen.getByRole("button", { name: /alpha/ });
    await fireEvent.click(alphaButton);
    expect(screen.getByText("alpha text")).toBeInTheDocument();
    const betaButton = screen.getByRole("button", { name: /beta/ });
    await fireEvent.click(betaButton);
    await waitFor(() =>
      expect(streamHeaders["hs_b:1"]).toBeDefined(),
    );
    expect(streamHeaders["hs_b:1"]["Last-Event-ID"]).toBeUndefined();
    expect(screen.queryByText("alpha text")).not.toBeInTheDocument();
    expect(document.querySelector(".placeholder")).toBeNull();

    await fireEvent.click(screen.getByRole("button", { name: /alpha/ }));
    await waitFor(() => expect(alphaCalls).toBeGreaterThanOrEqual(2));
    expect(streamHeaders["hs_a:2"]["Last-Event-ID"]).toBeUndefined();
  });

  it("renders turn-end errors and returns the session to idle", async () => {
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession({ run_state: "running" })]);
      if (path === "/api/sessions/hs_a/stream") {
        return sseResponse([sseFrame(1, "turn_end", { error: "boom" })]);
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("Turn error: boom")).toBeInTheDocument());
    await waitFor(() =>
      expect(document.querySelector("#active-sub")).toHaveTextContent("idle"),
    );
    expect(document.querySelector("#cancel-btn")).toHaveAttribute("hidden");
  });

  it("renders gap and reset stream controls before applying the new epoch", async () => {
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") {
        return sseResponse([
          controlFrame({
            type: "gap",
            stream_epoch: E1,
            from_seq: 5,
            to_seq: 9,
            oldest_seq: 10,
            latest_seq: 12,
          }),
          controlFrame({
            type: "reset",
            stream_epoch: E2,
            oldest_seq: 1,
            latest_seq: 4,
          }),
          sseFrame(1, "text_delta", { text: "after reset" }, E2),
        ]);
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("after reset")).toBeInTheDocument());
    expect(screen.getByText("missed 5 events")).toBeInTheDocument();
    expect(
      screen.getByText("stream reset; replaying events 1-4"),
    ).toBeInTheDocument();
  });

  it("renders tool cards from the hub's own replay frames around folded deltas", async () => {
    // Exactly what the hub writes per event: an `id` cursor, `event: message`
    // and the envelope. A full replay ring folds each run of deltas into one
    // event carrying the run's last seq, so replayed seqs skip ahead.
    const hubFrame = (seq, kind, fields = {}) =>
      "id: " +
      E1 +
      ":" +
      seq +
      "\nevent: message\ndata: " +
      JSON.stringify({
        seq,
        stream_epoch: E1,
        ts: 1,
        session_id: "sess-a",
        event: { kind, ...fields },
        truncated: false,
      }) +
      "\n\n";
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession({ run_state: "running" })]);
      if (path === "/api/sessions/hs_a/stream") {
        return sseResponse([
          hubFrame(1, "turn_start"),
          hubFrame(501, "reasoning_delta", { text: "r0 r1 r2" }),
          hubFrame(502, "tool_start", { id: "call_0", name: "shell", args: '{"command":"echo hi"}' }),
          hubFrame(503, "tool_output", { id: "call_0", chunk: "hi\n" }),
          hubFrame(504, "tool_end", { id: "call_0", name: "shell", result: "hi", ok: true }),
          hubFrame(1004, "reasoning_delta", { text: "r3 r4" }),
          hubFrame(1005, "tool_start", { id: "call_1", name: "read", args: '{"path":"x"}' }),
          hubFrame(1006, "tool_end", { id: "call_1", name: "read", result: "x", ok: false }),
        ]);
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    const badges = () =>
      Array.from(document.querySelectorAll(".tool-badge")).map((node) =>
        node.textContent.trim(),
      );
    await waitFor(() => expect(badges()).toEqual(["ok", "error"]));
    const names = Array.from(document.querySelectorAll(".tool-name")).map(
      (node) => node.textContent,
    );
    expect(names).toEqual(["shell", "read"]);
    expect(screen.getByText('{"command":"echo hi"}')).toBeInTheDocument();
    expect(screen.getByText("r0 r1 r2")).toBeInTheDocument();
    expect(screen.getByText("r3 r4")).toBeInTheDocument();
  });
});
