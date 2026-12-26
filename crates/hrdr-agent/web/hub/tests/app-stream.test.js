import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it, vi } from "vitest";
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
    expect(document.querySelector("#steer-toggle")).toBeNull();
    expect(screen.getByRole("button", { name: "Send" })).toBeInTheDocument();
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

  it("sends a plain prompt to a running turn, clears input and reports cancel failures", async () => {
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
    expect(document.querySelector("#steer-toggle")).toBeNull();
    const promptInput = document.querySelector("#prompt-input");
    await fireEvent.input(promptInput, { target: { value: "while running" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() => expect(screen.getByText("while running")).toBeInTheDocument());
    const promptRequest = requests.find((r) => r.path === "/api/sessions/hs_a/prompt");
    expect(promptRequest.init.method).toBe("POST");
    expect(promptRequest.init.headers["Content-Type"]).toBe("application/json");
    expect(JSON.parse(promptRequest.init.body)).toEqual({ text: "while running" });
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
    expect(document.querySelector(".tool-headline")).toBeNull();
    expect(screen.getByText('{"command":"echo hi"}')).toBeInTheDocument();
    expect(screen.getByText("r0 r1 r2")).toBeInTheDocument();
    expect(screen.getByText("r3 r4")).toBeInTheDocument();
  });

  it("shows a shell description as the card label and folds its raw args behind it", async () => {
    capturePollTimer();
    const long = "x".repeat(80);
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession({ run_state: "running" })]);
      if (path === "/api/sessions/hs_a/stream") {
        return sseResponse([
          sseFrame(1, "tool_start", {
            id: "call_0",
            name: "shell",
            args: JSON.stringify({
              command: "cargo test",
              description: "a\u001b[2Jb\u202e\nsecond",
            }),
          }),
          sseFrame(2, "tool_end", { id: "call_0", name: "shell", result: "ok", ok: true }),
          sseFrame(3, "tool_start", { id: "call_1", name: "shell", args: '{"command":"ls"}' }),
          sseFrame(4, "tool_end", { id: "call_1", name: "shell", result: "x", ok: true }),
          sseFrame(5, "tool_start", {
            id: "call_2",
            name: "shell",
            args: JSON.stringify({ command: "pwd", description: long }),
          }),
          sseFrame(6, "tool_end", { id: "call_2", name: "shell", result: "/", ok: true }),
          sseFrame(7, "tool_start", {
            id: "call_3",
            name: "shell",
            args: JSON.stringify({ command: "date", description: "" }),
          }),
          sseFrame(8, "tool_end", { id: "call_3", name: "shell", result: "today", ok: true }),
          sseFrame(9, "tool_start", {
            id: "call_4",
            name: "shell",
            args: JSON.stringify({ command: "whoami", description: "   \t\n  " }),
          }),
          sseFrame(10, "tool_end", { id: "call_4", name: "shell", result: "me", ok: true }),
        ]);
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(document.querySelectorAll(".tool-card").length).toBe(5));
    const cards = Array.from(document.querySelectorAll(".tool-card"));
    expect(cards[0].querySelector(".tool-headline")).toHaveTextContent("a[2Jb");
    const details = cards[0].querySelector("details.tool-args");
    expect(details).not.toBeNull();
    expect(details.open).toBe(false);
    expect(details.querySelector(".tool-pre")).toHaveTextContent('"command":"cargo test"');
    expect(cards[2].querySelector(".tool-headline")).toHaveTextContent("x".repeat(60));
    expect(cards[1].querySelector(".tool-headline")).toBeNull();
    expect(cards[1].querySelector("details.tool-args")).toBeNull();
    expect(cards[1].querySelector(".tool-pre")).toHaveTextContent('{"command":"ls"}');
    for (const card of [cards[3], cards[4]]) {
      expect(card.querySelector(".tool-headline")).toBeNull();
      expect(card.querySelector("details.tool-args")).toBeNull();
      expect(card.querySelector(".tool-label")).toHaveTextContent("Args");
    }
    expect(cards[3].querySelector(".tool-pre").textContent).toBe(
      JSON.stringify({ command: "date", description: "" }),
    );
    expect(cards[4].querySelector(".tool-pre").textContent).toBe(
      JSON.stringify({ command: "whoami", description: "   \t\n  " }),
    );
  });
});

describe("a failed turn that waits", () => {
  const NOTE = "failed turn: next try 14:32 (UTC+08:00)";
  const cancelButton = () => document.querySelector("#cancel-btn");
  const note = () => document.querySelector("#failed-turn");

  // Session a, whose stream is fed by the test, and an idle session b.
  function renderWaiting(frames) {
    // The page's own timer, told from the interval that `waitFor` sets.
    let poll;
    const setInterval = window.setInterval.bind(window);
    vi.spyOn(window, "setInterval").mockImplementation((fn, ms) => {
      if (ms < 1000) return setInterval(fn, ms);
      poll = fn;
      return 0;
    });
    const cancels = [];
    const encoder = new TextEncoder();
    let controller;
    let seq = 0;
    let session = {};
    let fetches = 0;
    const push = (kind, fields) =>
      controller.enqueue(encoder.encode(sseFrame(++seq, kind, fields)));
    const control = (payload) => controller.enqueue(encoder.encode(controlFrame(payload)));
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        fetches += 1;
        return jsonResponse([
          makeSession(session),
          makeSession({ hub_session_id: "hs_b", session_id: "sess-b", session_name: "session b" }),
        ]);
      }
      if (path === "/api/sessions/hs_a/stream") {
        const body = new ReadableStream({
          start(c) {
            controller = c;
            for (const [kind, fields] of frames) push(kind, fields);
          },
        });
        return { ok: true, status: 200, headers: {}, body };
      }
      if (path === "/api/sessions/hs_b/stream") return hangingStreamResponse();
      if (path === "/api/sessions/hs_a/cancel") {
        cancels.push(init.method);
        return jsonResponse({ ok: true });
      }
      throw new Error("unexpected fetch " + path);
    });
    render(App);
    return {
      cancels,
      control,
      poll: () => poll(),
      push,
      fetches: () => fetches,
      // What the list says of session a from now on.
      setSession: (overrides) => {
        session = overrides;
      },
    };
  }

  // As a session sends them: the status goes ahead of the end of the turn.
  const failed = [
    ["turn_start"],
    ["status_update", { run_state: "idle", detail: NOTE }],
    ["turn_end", { error: "402" }],
  ];

  it("says when the next try is and stops the retries", async () => {
    const page = renderWaiting(failed);
    await waitFor(() => expect(screen.getByText("Turn error: 402")).toBeInTheDocument());
    expect(note()).toHaveTextContent(NOTE);
    expect(note()).not.toHaveAttribute("hidden");
    expect(cancelButton()).not.toHaveAttribute("hidden");
    expect(cancelButton()).toHaveTextContent("Don't retry");
    expect(screen.queryByText(/Status \(idle\)/)).toBeNull();

    // The list is fetched anew every few seconds and knows nothing of it.
    const before = page.fetches();
    page.poll();
    await waitFor(() => expect(page.fetches()).toBeGreaterThan(before));
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(cancelButton()).not.toHaveAttribute("hidden");

    await fireEvent.click(cancelButton());
    await waitFor(() => expect(page.cancels).toEqual(["POST"]));
    page.push("status_update", { run_state: "idle" });
    await waitFor(() => expect(cancelButton()).toHaveAttribute("hidden"));
    expect(note()).toHaveAttribute("hidden");
  });

  it("has the plain Cancel again once the retry runs, and nothing after it", async () => {
    const page = renderWaiting(failed);
    await waitFor(() => expect(cancelButton()).toHaveTextContent("Don't retry"));
    page.setSession({ run_state: "running" });
    page.push("turn_start");
    await waitFor(() => expect(cancelButton()).toHaveTextContent("Cancel"));
    expect(cancelButton()).not.toHaveAttribute("hidden");
    expect(note()).toHaveAttribute("hidden");
    page.setSession({});
    page.push("turn_end", {});
    await waitFor(() => expect(cancelButton()).toHaveAttribute("hidden"));
  });

  it("goes by the list when that says the session is offline or runs", async () => {
    const page = renderWaiting(failed);
    await waitFor(() => expect(cancelButton()).toHaveTextContent("Don't retry"));

    // The list can be ahead of the stream's turn_start.
    page.setSession({ run_state: "running" });
    page.poll();
    await waitFor(() => expect(note()).toHaveAttribute("hidden"));
    expect(cancelButton()).toHaveTextContent("Cancel");
    expect(cancelButton()).not.toHaveAttribute("hidden");

    page.setSession({});
    page.poll();
    await waitFor(() => expect(note()).not.toHaveAttribute("hidden"));

    page.setSession({ connected: false });
    page.poll();
    await waitFor(() => expect(note()).toHaveAttribute("hidden"));
    expect(cancelButton()).toHaveAttribute("hidden");
  });

  it("offers nothing for another idle status with a detail", async () => {
    renderWaiting([["status_update", { run_state: "idle", detail: "resting" }]]);
    await waitFor(() =>
      expect(screen.getByText("Status (idle): resting")).toBeInTheDocument(),
    );
    expect(cancelButton()).toHaveAttribute("hidden");
    expect(note()).toHaveAttribute("hidden");
  });

  it("does not carry it to another session", async () => {
    renderWaiting(failed);
    await waitFor(() => expect(cancelButton()).not.toHaveAttribute("hidden"));
    await fireEvent.click(screen.getByText("session b"));
    await waitFor(() =>
      expect(document.querySelector("#active-title")).toHaveTextContent("session b"),
    );
    expect(cancelButton()).toHaveAttribute("hidden");
    expect(note()).toHaveAttribute("hidden");
  });

  it("forgets it when the hub starts the stream anew", async () => {
    const page = renderWaiting(failed);
    await waitFor(() => expect(cancelButton()).not.toHaveAttribute("hidden"));
    page.control({ type: "reset", stream_epoch: E2 });
    await waitFor(() => expect(cancelButton()).toHaveAttribute("hidden"));
  });
});
