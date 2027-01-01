import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import App from "../src/App.svelte";
import {
  E1,
  E2,
  authResponse,
  capturePollTimer,
  controllableSse,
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
    // Both activity sections arrive collapsed: the reader lists them.
    await waitFor(() =>
      expect(document.querySelectorAll(".activity-summary")).toHaveLength(2),
    );
    for (const summary of document.querySelectorAll(".activity-summary")) {
      await fireEvent.click(summary);
    }
    expect(screen.getByText("Status (waiting_ask): awaiting")).toBeInTheDocument();
    expect(screen.getByText("Hello world")).toBeInTheDocument();
    expect(screen.getByText("plan")).toBeInTheDocument();
    expect(screen.getByText("read")).toBeInTheDocument();
    // A `read` call draws its own card: the path as the headline and the file's
    // content in the content block, not the raw args JSON.
    expect(document.querySelector(".tool-headline")).toHaveTextContent('x');
    expect(screen.getByText("Content")).toBeInTheDocument();
    expect(screen.queryByText('{"path":"x"}')).toBeNull();
    // The core's tool entry holds the end's result, not the chunks it streamed.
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
        "Answered here: A",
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

  it("keeps one usage readout outside the transcript, replaced by each model round", async () => {
    capturePollTimer();
    const stream = controllableSse();
    let streamCalls = 0;
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession({ run_state: "running" })]);
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        return streamCalls === 1 ? stream.response : hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    stream.push(
      sseFrame(1, "usage", {
        prompt_tokens: 10,
        completion_tokens: 5,
        cost_usd: 0.01234,
        session_cost_usd: 0.5,
      }),
    );
    await waitFor(() =>
      expect(document.querySelector("#usage-status")).toHaveTextContent(
        "in: 10 · out: 5 · turn: $0.0123 · session: $0.5000",
      ),
    );
    // A later model round states the session's usage again: the one readout
    // moves on and the transcript gains no item for it.
    stream.push(sseFrame(2, "usage", { prompt_tokens: 20, completion_tokens: 8 }));
    await waitFor(() =>
      // Exact: a second readout or an appended cost would not match.
      expect(document.querySelector("#usage-status")).toHaveTextContent(
        /^in: 20 · out: 8$/,
      ),
    );
    expect(document.querySelectorAll("#usage-status")).toHaveLength(1);
    expect(document.querySelector("#transcript #usage-status")).toBeNull();
    expect(document.querySelector(".transcript-item")).toBeNull();
    stream.close();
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
        "Answered here: A",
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
    expect(document.querySelector("#cancel-btn")).not.toHaveAttribute("hidden");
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
    // The transcript shows the prompt at once; the box empties when the hub's
    // answer lands.
    await waitFor(() => expect(promptInput).toHaveValue(""));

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
      "This browser is offline, so sending is off until the connection returns. The transcript is preserved and the stream will resume when it does.",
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
          return sseResponse([
            sseFrame(1, "text_delta", { text: "alpha text" }),
            sseFrame(2, "usage", { prompt_tokens: 7, completion_tokens: 3 }),
          ]);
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
    await waitFor(() =>
      expect(document.querySelector("#usage-status")).toHaveTextContent("in: 7 · out: 3"),
    );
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
    // The usage readout is the session's too: it goes with the transcript.
    expect(document.querySelector("#usage-status")).toBeNull();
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
    await waitFor(() =>
      expect(document.querySelector(".error-card")).toHaveTextContent("boom"),
    );
    await waitFor(() =>
      expect(document.querySelector("#active-sub")).toHaveTextContent("idle"),
    );
    expect(document.querySelector("#cancel-btn")).toHaveAttribute("hidden");
  });

  it("shows an error notice at once and lets the turn_end add no second card", async () => {
    capturePollTimer();
    const stream = controllableSse();
    let streamCalls = 0;
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession({ run_state: "running" })]);
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        return streamCalls === 1 ? stream.response : hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    stream.push(sseFrame(1, "turn_start") + sseFrame(2, "notice", { message: "[error] boom" }));
    // The notice is the error card at once, before any turn_end exists.
    await waitFor(() =>
      expect(document.querySelector(".error-card")).toHaveTextContent("Turn error: boom"),
    );
    expect(document.querySelectorAll(".error-card").length).toBe(1);
    expect(screen.queryByText("[error] boom")).not.toBeInTheDocument();

    stream.push(sseFrame(3, "turn_end", { error: "boom" }));
    await waitFor(() => expect(document.querySelector("#active-sub")).toHaveTextContent("idle"));
    // The turn_end carried the error the notice already showed: no second card.
    expect(document.querySelectorAll(".error-card").length).toBe(1);
  });

  it("shows an error notice while the stream stays open", async () => {
    capturePollTimer();
    const stream = controllableSse();
    let streamCalls = 0;
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession({ run_state: "running" })]);
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        return streamCalls === 1 ? stream.response : hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    stream.push(sseFrame(1, "turn_start") + sseFrame(2, "notice", { message: "[error] boom" }));
    // The stream is never closed and no turn_end comes: the card must be on
    // the page from the notice alone.
    await waitFor(() =>
      expect(document.querySelector(".error-card")).toHaveTextContent("Turn error: boom"),
    );
    expect(document.querySelectorAll(".error-card").length).toBe(1);
    expect(screen.queryByText("[error] boom")).not.toBeInTheDocument();
  });

  it("shows two different error notices as two cards", async () => {
    capturePollTimer();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession({ run_state: "running" })]);
      if (path === "/api/sessions/hs_a/stream") {
        return sseResponse([
          sseFrame(1, "turn_start"),
          sseFrame(2, "notice", { message: "[error] first" }),
          sseFrame(3, "notice", { message: "[error] second" }),
        ]);
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    // Neither notice replaces the other: both show as their own card.
    await waitFor(() =>
      expect(document.querySelectorAll(".error-card").length).toBe(2),
    );
    const cards = Array.from(document.querySelectorAll(".error-card"));
    expect(cards[0]).toHaveTextContent("Turn error: first");
    expect(cards[1]).toHaveTextContent("Turn error: second");
  });

  it("shows each failed turn's own error card", async () => {
    capturePollTimer();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession({ run_state: "running" })]);
      if (path === "/api/sessions/hs_a/stream") {
        return sseResponse([
          sseFrame(1, "turn_start"),
          sseFrame(2, "notice", { message: "[error] first" }),
          sseFrame(3, "turn_start"),
          sseFrame(4, "notice", { message: "[error] second" }),
          sseFrame(5, "turn_end", { error: "second" }),
        ]);
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    // The second turn's `turn_start` clears the memory, so the second failure
    // shows its own card, and the turn_end adds no third.
    await waitFor(() =>
      expect(document.querySelectorAll(".error-card").length).toBe(2),
    );
    const cards = Array.from(document.querySelectorAll(".error-card"));
    expect(cards[0]).toHaveTextContent("Turn error: first");
    expect(cards[1]).toHaveTextContent("Turn error: second");
    await waitFor(() => expect(document.querySelector("#active-sub")).toHaveTextContent("idle"));
    expect(document.querySelectorAll(".error-card").length).toBe(2);
  });

  it("draws the turn's one error card again when the turn_end replays after a reconnect", async () => {
    let streamCalls = 0;
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession({ run_state: "running" })]);
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        if (streamCalls === 1) {
          return sseResponse([
            sseFrame(1, "turn_start"),
            sseFrame(2, "notice", { message: "[error] boom" }),
            sseFrame(3, "turn_end", { error: "boom" }),
          ]);
        }
        if (streamCalls === 2) {
          // The reconnect lost the cursor: the hub replays its tail under a
          // new epoch, the turn_end included.
          return sseResponse([
            controlFrame({
              type: "reset",
              stream_epoch: E2,
              oldest_seq: 1,
              latest_seq: 1,
            }),
            sseFrame(1, "turn_end", { error: "boom" }, E2),
          ]);
        }
        return hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(document.querySelector(".error-card")).toHaveTextContent("Turn error: boom"),
    );
    expect(document.querySelectorAll(".error-card").length).toBe(1);
    // The card the error notice drew before the reset.
    const oldCard = document.querySelector(".error-card");
    // The replayed stream is on the page: its reset notice names the range,
    // and the transcript it started draws the turn's one card again — a new
    // card from the replayed turn_end, not the old one kept beside it.
    await waitFor(
      () => expect(screen.getByText("stream reset; replaying events 1-1")).toBeInTheDocument(),
      { timeout: 5000 },
    );
    await waitFor(() => {
      const card = document.querySelector(".error-card");
      expect(card).toHaveTextContent("Turn error: boom");
      expect(card).not.toBe(oldCard);
    });
    expect(document.querySelectorAll(".error-card").length).toBe(1);
    expect(screen.queryByText("[error] boom")).not.toBeInTheDocument();
  });

  it("renders a gap control notice before applying the new epoch", async () => {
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
          sseFrame(10, "text_delta", { text: "after gap" }),
        ]);
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("after gap")).toBeInTheDocument());
    expect(screen.getByText("missed 5 events")).toBeInTheDocument();
  });

  it("clears the transcript a reset replaces, so the replay draws each event once", async () => {
    capturePollTimer();
    let askReplied = false;
    let streamCalls = 0;
    const stream = controllableSse();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        return jsonResponse([makeSession({ run_state: "waiting_ask" })]);
      }
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        return streamCalls === 1 ? stream.response : hangingStreamResponse();
      }
      if (path === "/api/sessions/hs_a/ask/req1") {
        askReplied = true;
        return jsonResponse({ ok: true });
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    // The stream a hub held before it restarted: a prompt, its answer, the
    // turn's error card and a question the reader answers on this page.
    const streamEvents = [
      ["turn_start", {}],
      ["user_message", { text: "how do I fix it?" }],
      ["text_delta", { text: "first answer" }],
      ["notice", { message: "[error] boom" }],
      [
        "ask_prompt",
        { request_id: "req1", question: "Which one?", options: ["A", "B"] },
      ],
      ["status_update", { run_state: "running" }],
    ];
    const frames = (epoch, from = 1) =>
      streamEvents
        .slice(from - 1)
        .map(([kind, fields], index) => sseFrame(from + index, kind, fields, epoch))
        .join("");
    stream.push(frames(E1));
    await waitFor(() => expect(screen.getByText("Which one?")).toBeInTheDocument());
    expect(document.querySelectorAll(".msg-user")).toHaveLength(1);
    expect(document.querySelectorAll(".msg-assistant")).toHaveLength(1);
    expect(document.querySelectorAll(".error-card")).toHaveLength(1);
    await fireEvent.click(screen.getByRole("button", { name: "1. A" }));
    await waitFor(() =>
      expect(document.querySelector(".interactive-status")).toHaveTextContent(
        "Answered here: A",
      ),
    );
    expect(askReplied).toBe(true);

    // The hub restarts: a new epoch, a `Reset` and the whole ring again.
    stream.push(
      controlFrame({ type: "reset", stream_epoch: E2, oldest_seq: 1, latest_seq: 6 }) +
        frames(E2),
    );
    await waitFor(() =>
      expect(
        screen.getByText("stream reset; replaying events 1-6"),
      ).toBeInTheDocument(),
    );
    await waitFor(() => expect(screen.getByText("first answer")).toBeInTheDocument());

    // One of each, and one reset notice ahead of the replay it announces.
    expect(screen.getAllByText("stream reset; replaying events 1-6")).toHaveLength(1);
    expect(document.querySelectorAll(".msg-user")).toHaveLength(1);
    expect(screen.getAllByText("how do I fix it?")).toHaveLength(1);
    expect(document.querySelectorAll(".msg-assistant")).toHaveLength(1);
    expect(screen.getAllByText("first answer")).toHaveLength(1);
    expect(document.querySelectorAll(".error-card")).toHaveLength(1);
    expect(document.querySelectorAll(".interactive-card")).toHaveLength(1);
    const notice = screen.getByText("stream reset; replaying events 1-6");
    expect(
      notice.compareDocumentPosition(screen.getByText("how do I fix it?")) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    stream.close();
  });

  it("replaces the reset notice when the hub resets the stream again", async () => {
    capturePollTimer();
    let streamCalls = 0;
    const stream = controllableSse();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        return streamCalls === 1 ? stream.response : hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    const reset = controlFrame({
      type: "reset",
      stream_epoch: E2,
      oldest_seq: 1,
      latest_seq: 1,
    });
    stream.push(reset + sseFrame(1, "text_delta", { text: "after reset" }, E2));
    await waitFor(() =>
      expect(
        screen.getByText("stream reset; replaying events 1-1"),
      ).toBeInTheDocument(),
    );
    // A second `Reset` under the same epoch: the page starts the transcript
    // again, so it still shows one notice and one answer.
    stream.push(reset + sseFrame(1, "text_delta", { text: "after reset" }, E2));
    await waitFor(() =>
      expect(screen.getByText("after reset")).toBeInTheDocument(),
    );
    expect(screen.getAllByText("stream reset; replaying events 1-1")).toHaveLength(1);
    expect(document.querySelectorAll(".msg-assistant")).toHaveLength(1);
    stream.close();
  });

  it("keeps the transcript a reconnect's cursor replay adds to", async () => {
    const streamHeaders = [];
    let streamCalls = 0;
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        streamHeaders.push(Object.assign({}, init.headers || {}));
        if (streamCalls === 1) {
          return sseResponse([
            sseFrame(1, "user_message", { text: "how do I fix it?" }),
            sseFrame(2, "text_delta", { text: "first answer" }),
          ]);
        }
        if (streamCalls === 2) {
          // The hub still has the cursor: it replays the tail after it alone.
          return sseResponse([
            sseFrame(3, "text_delta", { text: " and more" }),
            sseFrame(4, "notice", { message: "still here" }),
          ]);
        }
        return hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("first answer")).toBeInTheDocument());
    await waitFor(
      () => expect(screen.getByText("first answer and more")).toBeInTheDocument(),
      { timeout: 5000 },
    );
    expect(streamHeaders[1]["Last-Event-ID"]).toBe(E1 + ":2");
    expect(document.querySelectorAll(".msg-user")).toHaveLength(1);
    expect(document.querySelectorAll(".msg-assistant")).toHaveLength(1);
    expect(screen.getAllByText("still here")).toHaveLength(1);
    expect(screen.queryByText(/stream reset/)).not.toBeInTheDocument();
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
    // The run of thinking and tool calls is one collapsed section until the
    // reader opens it.
    await waitFor(() =>
      expect(document.querySelector(".activity-summary")).toBeTruthy(),
    );
    await fireEvent.click(document.querySelector(".activity-summary"));
    await waitFor(() => expect(badges()).toEqual(["ok", "error"]));
    const names = Array.from(document.querySelectorAll(".tool-name")).map(
      (node) => node.textContent,
    );
    expect(names).toEqual(["shell", "read"]);
    expect(document.querySelector(".tool-headline")).toHaveTextContent("echo hi");
    expect(document.querySelector(".tool-terminal")).toHaveTextContent("echo hi");
    expect(screen.getByText("r0 r1 r2")).toBeInTheDocument();
    expect(screen.getByText("r3 r4")).toBeInTheDocument();
  });

  it("shows a shell description as the card label and its command in the terminal block", async () => {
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
    await waitFor(() =>
      expect(document.querySelector(".activity-summary")).toBeTruthy(),
    );
    await fireEvent.click(document.querySelector(".activity-summary"));
    await waitFor(() => expect(document.querySelectorAll(".tool-card").length).toBe(5));
    const cards = Array.from(document.querySelectorAll(".tool-card"));
    expect(cards[0].querySelector(".tool-headline")).toHaveTextContent("a[2Jb");
    expect(cards[0].querySelector(".tool-terminal")).toHaveTextContent("cargo test");
    expect(cards[0].open).toBe(false);
    expect(cards[2].querySelector(".tool-headline")).toHaveTextContent("x".repeat(60));
    expect(cards[1].querySelector(".tool-headline")).toHaveTextContent("ls");
    expect(cards[1].querySelector(".tool-terminal")).toHaveTextContent("ls");
    expect(cards[3].querySelector(".tool-headline")).toHaveTextContent("date");
    expect(cards[4].querySelector(".tool-headline")).toHaveTextContent("whoami");
    expect(cards[3].querySelector(".tool-terminal").textContent).toBe("$ date");
    expect(cards[4].querySelector(".tool-terminal").textContent).toBe("$ whoami");
    // The raw args JSON the old card dumped is drawn nowhere.
    for (const card of cards) {
      expect(card.textContent).not.toContain('{"command"');
    }
  });

  const twoSessionsFetch = (onPrompt) => (path, init) => {
    if (path === "/api/auth") return authResponse("bearer");
    if (path === "/api/sessions") {
      return jsonResponse([
        makeSession({ session_name: "alpha" }),
        makeSession({ hub_session_id: "hs_b", session_name: "beta" }),
      ]);
    }
    if (path === "/api/sessions/hs_a/stream" || path === "/api/sessions/hs_b/stream") {
      return hangingStreamResponse();
    }
    if (path === "/api/sessions/hs_a/prompt") return onPrompt(init);
    throw new Error("unexpected fetch " + path);
  };

  async function clickSessionNamed(name) {
    // The session list arrives with the first refresh; wait for the row the
    // way the other tests pick a session.
    let row = null;
    await waitFor(() => {
      row = screen.getByRole("button", { name: new RegExp(name) });
      expect(row).toBeInTheDocument();
    });
    return fireEvent.click(row);
  }

  it("keeps a half-written prompt per session id", async () => {
    capturePollTimer();
    installFetch(twoSessionsFetch(() => jsonResponse({ ok: true })));

    render(App);
    await waitFor(() => expect(document.querySelector("#prompt-input")).toBeTruthy());
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "draft for alpha" } });
    expect(input).toHaveValue("draft for alpha");

    // Switching stores alpha's draft and restores beta's (empty) one.
    await clickSessionNamed("beta");
    await waitFor(() => expect(document.querySelector("#prompt-input")).toHaveValue(""));

    await fireEvent.input(document.querySelector("#prompt-input"), {
      target: { value: "draft for beta" },
    });

    // Coming back restores alpha's draft instead of beta's text.
    await clickSessionNamed("alpha");
    await waitFor(() =>
      expect(document.querySelector("#prompt-input")).toHaveValue("draft for alpha"),
    );
  });

  it("clears only the sent session's draft when the user switches mid-send", async () => {
    capturePollTimer();
    let finishPrompt;
    const promptInFlight = new Promise((resolve) => {
      finishPrompt = resolve;
    });
    const fetchMock = installFetch(
      twoSessionsFetch(() => promptInFlight.then(() => jsonResponse({ ok: true }))),
    );

    render(App);
    await waitFor(() => expect(document.querySelector("#prompt-input")).toBeTruthy());
    // The composer is disabled until the session list has loaded and a session
    // is selected; wait for it or the click does nothing and nothing is sent.
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "alpha text" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(
          ([path]) => path === "/api/sessions/hs_a/prompt",
        ),
      ).toBe(true),
    );

    // Switch to beta while alpha's send is still in flight.
    await clickSessionNamed("beta");
    await waitFor(() => expect(document.querySelector("#prompt-input")).toHaveValue(""));
    await fireEvent.input(document.querySelector("#prompt-input"), {
      target: { value: "beta text" },
    });

    finishPrompt();
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    // Alpha's send completed, but beta's draft must survive it.
    expect(document.querySelector("#prompt-input")).toHaveValue("beta text");

    // Alpha's own draft was cleared by its send.
    await clickSessionNamed("alpha");
    await waitFor(() => expect(document.querySelector("#prompt-input")).toHaveValue(""));
  });

  it("keeps text typed in the same session while its send is in flight", async () => {
    capturePollTimer();
    let finishPrompt;
    const promptInFlight = new Promise((resolve) => {
      finishPrompt = resolve;
    });
    const requests = [];
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") return hangingStreamResponse();
      if (path === "/api/sessions/hs_a/prompt") {
        requests.push(JSON.parse(init.body));
        return promptInFlight.then(() => jsonResponse({ ok: true }));
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "sent text" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() => expect(requests).toHaveLength(1));
    expect(requests[0]).toEqual({ text: "sent text" });

    // The user keeps typing while the send is still in flight.
    await fireEvent.input(input, { target: { value: "sent text plus more" } });

    finishPrompt();
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    // The sent text reaches the transcript; what was typed afterwards stays.
    expect(screen.getByText("sent text")).toBeInTheDocument();
    expect(document.querySelector("#prompt-input")).toHaveValue(
      "sent text plus more",
    );
  });

  it("keeps text typed after switching away and back during a send", async () => {
    capturePollTimer();
    let finishPrompt;
    const promptInFlight = new Promise((resolve) => {
      finishPrompt = resolve;
    });
    const fetchMock = installFetch(
      twoSessionsFetch(() => promptInFlight.then(() => jsonResponse({ ok: true }))),
    );

    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "alpha text" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(
          ([path]) => path === "/api/sessions/hs_a/prompt",
        ),
      ).toBe(true),
    );

    // Away and back while the send is in flight, then more typing.
    await clickSessionNamed("beta");
    await waitFor(() => expect(document.querySelector("#prompt-input")).toHaveValue(""));
    await clickSessionNamed("alpha");
    await waitFor(() => expect(document.querySelector("#prompt-input")).toHaveValue("alpha text"));
    await fireEvent.input(document.querySelector("#prompt-input"), {
      target: { value: "alpha text plus more" },
    });

    finishPrompt();
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    expect(document.querySelector("#prompt-input")).toHaveValue(
      "alpha text plus more",
    );
  });

  it("keeps a draft typed during a send when the user then switches away", async () => {
    capturePollTimer();
    let finishPrompt;
    const promptInFlight = new Promise((resolve) => {
      finishPrompt = resolve;
    });
    const fetchMock = installFetch(
      twoSessionsFetch(() => promptInFlight.then(() => jsonResponse({ ok: true }))),
    );

    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "alpha text" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(
          ([path]) => path === "/api/sessions/hs_a/prompt",
        ),
      ).toBe(true),
    );

    // Type on, then leave the session before the send completes: the newer
    // text is stored as alpha's draft by the switch.
    await fireEvent.input(input, { target: { value: "alpha text plus more" } });
    await clickSessionNamed("beta");
    await waitFor(() => expect(document.querySelector("#prompt-input")).toHaveValue(""));

    finishPrompt();
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );

    // Alpha's draft still holds the text typed during the send.
    await clickSessionNamed("alpha");
    await waitFor(() =>
      expect(document.querySelector("#prompt-input")).toHaveValue(
        "alpha text plus more",
      ),
    );
  });

  it("empties the box after a send the user did not type over", async () => {
    capturePollTimer();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") return hangingStreamResponse();
      if (path === "/api/sessions/hs_a/prompt") return jsonResponse({ ok: true });
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "plain text" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() => expect(screen.getByText("plain text")).toBeInTheDocument());
    // The prompt is on the page at once; the box empties on the hub's answer.
    await waitFor(() => expect(input).toHaveValue(""));
  });

  it("sends one prompt for two Ctrl+Enter presses during one send", async () => {
    capturePollTimer();
    let finishPrompt;
    const promptInFlight = new Promise((resolve) => {
      finishPrompt = resolve;
    });
    const requests = [];
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") return hangingStreamResponse();
      if (path === "/api/sessions/hs_a/prompt") {
        requests.push(JSON.parse(init.body));
        return promptInFlight.then(() => jsonResponse({ ok: true }));
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "ctrl enter text" } });
    await fireEvent.keyDown(input, { key: "Enter", ctrlKey: true });
    await waitFor(() => expect(requests).toHaveLength(1));

    // The second press arrives while the first send is still in flight: only
    // the Send button is disabled, so the keydown reaches sendPrompt itself.
    await fireEvent.keyDown(input, { key: "Enter", ctrlKey: true });
    finishPrompt();
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    expect(requests).toHaveLength(1);
    expect(screen.getAllByText("ctrl enter text")).toHaveLength(1);
  });

  it("keeps a draft while its session is missing from the list", async () => {
    capturePollTimer();
    const alpha = makeSession({ session_name: "alpha" });
    const beta = makeSession({
      hub_session_id: "hs_b",
      session_id: "sess-b",
      session_name: "beta",
    });
    let onlyBeta = false;
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        return jsonResponse(onlyBeta ? [beta] : [alpha, beta]);
      }
      if (path === "/api/sessions/hs_a/stream" || path === "/api/sessions/hs_b/stream") {
        return hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(document.querySelector("#prompt-input")).toBeTruthy());
    await clickSessionNamed("alpha");
    await fireEvent.input(document.querySelector("#prompt-input"), {
      target: { value: "draft for alpha" },
    });

    // The next list leaves alpha out (a hub restart, an evicted entry): the
    // selection falls to beta, and alpha's draft must not show there.
    onlyBeta = true;
    await fireEvent.click(document.querySelector("#refresh-btn"));
    await waitFor(() =>
      expect(document.querySelector("#active-title")).toHaveTextContent("beta"),
    );
    expect(document.querySelector("#prompt-input")).toHaveValue("");

    // The list brings alpha back: its draft is still there.
    onlyBeta = false;
    await fireEvent.click(document.querySelector("#refresh-btn"));
    await clickSessionNamed("alpha");
    await waitFor(() =>
      expect(document.querySelector("#prompt-input")).toHaveValue("draft for alpha"),
    );
  });

  // The open ask queue as the node states it (`ask_queue`), and the card the
  // ask prompt opens for its front question.
  const queueFrame = (seq, asks) => sseFrame(seq, "ask_queue", { asks });
  const promptFrame = (seq, requestId, question, options = ["A", "B"]) =>
    sseFrame(seq, "ask_prompt", { request_id: requestId, question, options });

  it("keeps a question open and answerable after the turn that asked it ended", async () => {
    capturePollTimer();
    let listCalls = 0;
    let streamCalls = 0;
    const stream = controllableSse();
    const replies = [];
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        listCalls += 1;
        // The boot list lands; a refresh a status update starts never answers,
        // so only the stream settles the cards.
        if (listCalls === 1) {
          return jsonResponse([makeSession({ run_state: "running" })]);
        }
        return new Promise(() => {});
      }
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        return streamCalls === 1 ? stream.response : hangingStreamResponse();
      }
      if (path === "/api/sessions/hs_a/ask/req1") {
        replies.push({ path, body: JSON.parse(init.body) });
        return jsonResponse({ ok: true });
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    // A queued question: the queue states it and the prompt opens its card.
    stream.push(
      queueFrame(1, [
        { request_id: "req1", question: "Ship it?", options: ["Yes", "No"] },
      ]),
    );
    stream.push(promptFrame(2, "req1", "Ship it?", ["Yes", "No"]));
    await waitFor(() =>
      expect(document.querySelectorAll(".interactive-card")).toHaveLength(1),
    );

    // The turn that asked ends while the question still waits: the run state
    // drops to idle and the card must not close on it.
    stream.push(sseFrame(3, "turn_end", {}));
    await waitFor(() =>
      expect(document.querySelector("#active-sub")).toHaveTextContent("idle"),
    );
    const card = document.querySelectorAll(".interactive-card")[0];
    expect(card.querySelector(".interactive-status")).toHaveTextContent("");
    for (const button of card.querySelectorAll("button")) {
      expect(button).not.toBeDisabled();
    }

    // Answering it from the queue view marks the card it belongs to.
    await fireEvent.click(
      document.querySelector("#ask-queue .ask-queue-actions .btn"),
    );
    await waitFor(() =>
      expect(replies).toEqual([
        {
          path: "/api/sessions/hs_a/ask/req1",
          body: { option: 0, chat_about_it: false },
        },
      ]),
    );
    await waitFor(() =>
      expect(
        document
          .querySelectorAll(".interactive-card")[0]
          .querySelector(".interactive-status"),
      ).toHaveTextContent("Answered here: Yes"),
    );

    // The node states the queue without it: the entry leaves the view and the
    // card keeps the answer it was given here.
    stream.push(queueFrame(4, []));
    await waitFor(() =>
      expect(document.querySelectorAll("#ask-queue")).toHaveLength(0),
    );
    expect(
      document
        .querySelectorAll(".interactive-card")[0]
        .querySelector(".interactive-status"),
    ).toHaveTextContent("Answered here: Yes");
    stream.close();
  });

  it("posts no second reply while the answered question is still in the queue", async () => {
    capturePollTimer();
    let listCalls = 0;
    let streamCalls = 0;
    const stream = controllableSse();
    const replies = [];
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        listCalls += 1;
        if (listCalls === 1) {
          return jsonResponse([makeSession({ run_state: "waiting_ask" })]);
        }
        return new Promise(() => {});
      }
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        return streamCalls === 1 ? stream.response : hangingStreamResponse();
      }
      if (path === "/api/sessions/hs_a/ask/req1") {
        replies.push({ path, body: JSON.parse(init.body) });
        return jsonResponse({ ok: true });
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    stream.push(
      queueFrame(1, [
        { request_id: "req1", question: "Ship it?", options: ["Yes", "No"] },
      ]),
    );
    stream.push(promptFrame(2, "req1", "Ship it?", ["Yes", "No"]));
    await waitFor(() =>
      expect(document.querySelectorAll("#ask-queue .ask-queue-entry")).toHaveLength(
        1,
      ),
    );

    // The reply lands, but the node has not dropped the entry from the queue
    // yet: its buttons must stay dead, so a second click cannot post a reply
    // the node would refuse.
    await fireEvent.click(
      document.querySelector("#ask-queue .ask-queue-actions .btn"),
    );
    await waitFor(() => expect(replies).toHaveLength(1));
    const entry = document.querySelector("#ask-queue .ask-queue-actions");
    for (const button of entry.querySelectorAll("button")) {
      expect(button).toBeDisabled();
    }
    await fireEvent.click(entry.querySelector("button"));
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(replies).toHaveLength(1);
    expect(document.querySelector("#toast")).toHaveTextContent(/^$/);

    // The queue drops it: the mark goes with the entry, and a question asked
    // afterwards is answerable again.
    stream.push(
      queueFrame(3, [
        { request_id: "req2", question: "And this?", options: ["C", "D"] },
      ]),
    );
    await waitFor(() =>
      expect(
        document.querySelectorAll("#ask-queue .ask-queue-entry")[0],
      ).toHaveAttribute("data-request-id", "req2"),
    );
    const next = document.querySelector(
      "#ask-queue .ask-queue-entry[data-request-id='req2'] .ask-queue-actions",
    );
    for (const button of next.querySelectorAll("button")) {
      expect(button).not.toBeDisabled();
    }
    stream.close();
  });

  it("draws the whole open queue, counts it and answers any question from it", async () => {
    capturePollTimer();
    let listCalls = 0;
    let streamCalls = 0;
    const stream = controllableSse();
    const replies = [];
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        listCalls += 1;
        if (listCalls === 1) {
          return jsonResponse([makeSession({ run_state: "running" })]);
        }
        return new Promise(() => {});
      }
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        return streamCalls === 1 ? stream.response : hangingStreamResponse();
      }
      if (path.startsWith("/api/sessions/hs_a/ask/")) {
        replies.push({ path, body: JSON.parse(init.body) });
        return jsonResponse({ ok: true });
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    stream.push(
      queueFrame(1, [
        { request_id: "req1", question: "First?", options: ["A", "B"] },
        { request_id: "req2", question: "Second?", options: ["C", "D"] },
      ]),
    );
    stream.push(promptFrame(2, "req1", "First?"));
    await waitFor(() =>
      expect(document.querySelectorAll("#ask-queue .ask-queue-entry")).toHaveLength(2),
    );

    const queue = document.querySelector("#ask-queue");
    expect(queue.querySelector(".ask-queue-head")).toHaveTextContent(
      "Question · 2 open",
    );
    const entries = queue.querySelectorAll(".ask-queue-entry");
    expect(entries[0]).toHaveAttribute("data-request-id", "req1");
    expect(entries[1]).toHaveAttribute("data-request-id", "req2");
    expect(entries[1]).toHaveTextContent("Second?");

    // A question waiting behind the front answers its own request id.
    await fireEvent.click(entries[1].querySelector(".ask-queue-actions .btn"));
    await waitFor(() =>
      expect(replies).toEqual([
        {
          path: "/api/sessions/hs_a/ask/req2",
          body: { option: 0, chat_about_it: false },
        },
      ]),
    );

    // The node states the queue without it: the entry leaves the view, the
    // count goes with it, and the question still open stays answerable.
    stream.push(
      queueFrame(3, [
        { request_id: "req1", question: "First?", options: ["A", "B"] },
      ]),
    );
    await waitFor(() =>
      expect(document.querySelectorAll("#ask-queue .ask-queue-entry")).toHaveLength(1),
    );
    expect(
      document.querySelector("#ask-queue .ask-queue-head"),
    ).toHaveTextContent(/^Question$/);
    const card = document.querySelectorAll(".interactive-card")[0];
    expect(card.querySelector(".interactive-status")).toHaveTextContent("");
    for (const button of card.querySelectorAll("button")) {
      expect(button).not.toBeDisabled();
    }
    stream.close();
  });

  it("closes a card whose question left the queue and keeps the one still in it", async () => {
    capturePollTimer();
    let listCalls = 0;
    let streamCalls = 0;
    const stream = controllableSse();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        listCalls += 1;
        if (listCalls === 1) {
          return jsonResponse([makeSession({ run_state: "running" })]);
        }
        return new Promise(() => {});
      }
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        return streamCalls === 1 ? stream.response : hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    stream.push(
      queueFrame(1, [
        { request_id: "req1", question: "First?", options: ["A", "B"] },
        { request_id: "req2", question: "Second?", options: ["C", "D"] },
      ]),
    );
    stream.push(promptFrame(2, "req1", "First?"));
    await waitFor(() =>
      expect(document.querySelectorAll(".interactive-card")).toHaveLength(1),
    );

    // The front question is answered on another client: the node states a
    // queue without it, and the session runs on.
    stream.push(sseFrame(3, "status_update", { run_state: "running" }));
    stream.push(
      queueFrame(4, [
        { request_id: "req2", question: "Second?", options: ["C", "D"] },
      ]),
    );
    await waitFor(() => {
      const first = document.querySelectorAll(".interactive-card")[0];
      expect(first.querySelector(".interactive-status")).toHaveTextContent(
        "Answered elsewhere",
      );
    });
    const first = document.querySelectorAll(".interactive-card")[0];
    for (const button of first.querySelectorAll("button")) {
      expect(button).toBeDisabled();
    }
    // The question behind it is the one still open, in the queue view.
    const entries = document.querySelectorAll("#ask-queue .ask-queue-entry");
    expect(entries).toHaveLength(1);
    expect(entries[0]).toHaveAttribute("data-request-id", "req2");
    stream.close();
  });

  it("reopens the card whose reply failed while its question is still in the queue", async () => {
    capturePollTimer();
    let failAsk;
    const replyResult = new Promise((resolve) => {
      failAsk = resolve;
    });
    let listCalls = 0;
    let streamCalls = 0;
    const stream = controllableSse();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        listCalls += 1;
        if (listCalls === 1) {
          return jsonResponse([makeSession({ run_state: "waiting_ask" })]);
        }
        return new Promise(() => {});
      }
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        return streamCalls === 1 ? stream.response : hangingStreamResponse();
      }
      if (path === "/api/sessions/hs_a/ask/req1") return replyResult;
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    stream.push(
      queueFrame(1, [
        { request_id: "req1", question: "First?", options: ["A", "B"] },
      ]),
    );
    stream.push(promptFrame(2, "req1", "First?"));
    await waitFor(() =>
      expect(document.querySelectorAll(".interactive-card")).toHaveLength(1),
    );

    // The reply stays in flight: the card owns itself and its buttons wait.
    await fireEvent.click(
      document.querySelector(".interactive-card .interactive-actions .btn"),
    );
    await waitFor(() =>
      expect(screen.getByText("Sending reply…")).toBeInTheDocument(),
    );
    for (const button of document
      .querySelectorAll(".interactive-card")[0]
      .querySelectorAll("button")) {
      expect(button).toBeDisabled();
    }

    // The reply fails, and the question is still in the queue: the card opens
    // again, answerable, with the failure on it.
    failAsk(jsonResponse({ ok: false, error: "nope" }));
    await waitFor(() => {
      const card = document.querySelectorAll(".interactive-card")[0];
      expect(card.querySelector(".interactive-status")).toHaveTextContent(
        "Failed: nope",
      );
    });
    const card = document.querySelectorAll(".interactive-card")[0];
    for (const button of card.querySelectorAll("button")) {
      expect(button).not.toBeDisabled();
    }
    stream.close();
  });

  it("leaves the other session's open question alone when a reply fails after a switch", async () => {
    capturePollTimer();
    let failAsk;
    const replyResult = new Promise((resolve) => {
      failAsk = resolve;
    });
    let listCalls = 0;
    let alphaStreamCalls = 0;
    let betaStreamCalls = 0;
    const betaStream = controllableSse();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        listCalls += 1;
        if (listCalls === 1) {
          return jsonResponse([
            makeSession({ session_name: "alpha" }),
            makeSession({
              hub_session_id: "hs_b",
              session_id: "sess-b",
              session_name: "beta",
            }),
          ]);
        }
        // The hub lost beta while its last run state was running; the
        // offline plan keeps the open question as it is.
        return jsonResponse([
          makeSession({ session_name: "alpha" }),
          makeSession({
            hub_session_id: "hs_b",
            session_id: "sess-b",
            session_name: "beta",
            connected: false,
            run_state: "running",
          }),
        ]);
      }
      if (path === "/api/sessions/hs_a/stream") {
        alphaStreamCalls += 1;
        if (alphaStreamCalls === 1) {
          return sseResponse([
            sseFrame(1, "ask_prompt", {
              request_id: "req1",
              question: "Alpha?",
              options: ["A", "B"],
            }),
          ]);
        }
        return hangingStreamResponse();
      }
      if (path === "/api/sessions/hs_b/stream") {
        betaStreamCalls += 1;
        return betaStreamCalls === 1 ? betaStream.response : hangingStreamResponse();
      }
      if (path === "/api/sessions/hs_a/ask/req1") return replyResult;
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("Alpha?")).toBeInTheDocument());
    await fireEvent.click(screen.getByRole("button", { name: "1. A" }));
    await waitFor(() => expect(screen.getByText("Sending reply…")).toBeInTheDocument());

    // Switch to beta while alpha's reply is in flight; beta's question opens.
    await clickSessionNamed("beta");
    betaStream.push(
      sseFrame(1, "ask_prompt", {
        request_id: "req-b",
        question: "Beta?",
        options: ["A", "B"],
      }),
    );
    await waitFor(() => expect(screen.getByText("Beta?")).toBeInTheDocument());

    // A refresh reports beta gone with a stale running state: the offline
    // plan keeps the open question as it is.
    await fireEvent.click(document.querySelector("#refresh-btn"));
    await waitFor(() =>
      expect(document.querySelector('[data-kind="offline"]')).toBeInTheDocument(),
    );
    expect(document.querySelector("#active-title")).toHaveTextContent("beta");

    // Alpha's reply fails now: the cards on the page are beta's, so alpha's
    // failure must not settle them from beta's stale state.
    failAsk(jsonResponse({ ok: false, error: "nope" }));
    await new Promise((resolve) => setTimeout(resolve, 20));
    const cards = document.querySelectorAll(".interactive-card");
    expect(cards).toHaveLength(1);
    expect(cards[0].querySelector(".interactive-status")).toHaveTextContent("");
  });

  it("says plainly that an offline session's open question cannot be answered here", async () => {
    capturePollTimer();
    let listCalls = 0;
    let streamCalls = 0;
    const stream = controllableSse();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        listCalls += 1;
        if (listCalls === 1) {
          return jsonResponse([makeSession({ run_state: "running" })]);
        }
        // The node dropped away with its question still open.
        return jsonResponse([
          makeSession({ connected: false, run_state: "offline" }),
        ]);
      }
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls += 1;
        return streamCalls === 1 ? stream.response : hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    stream.push(
      queueFrame(1, [
        { request_id: "req1", question: "Ship it?", options: ["Yes", "No"] },
      ]),
    );
    stream.push(promptFrame(2, "req1", "Ship it?", ["Yes", "No"]));
    await waitFor(() =>
      expect(document.querySelectorAll("#ask-queue .ask-queue-entry")).toHaveLength(1),
    );
    expect(
      document.querySelectorAll("#ask-queue .ask-queue-actions"),
    ).toHaveLength(1);

    await fireEvent.click(document.querySelector("#refresh-btn"));
    await waitFor(() =>
      expect(
        document.querySelector("#ask-queue .ask-queue-note"),
      ).toHaveTextContent(
        "This session is offline; this question cannot be answered here.",
      ),
    );
    expect(document.querySelector("#ask-queue .ask-queue-actions")).toBeNull();
    expect(document.querySelector("#ask-queue")).toHaveTextContent("Ship it?");
    stream.close();
  });

  it("says plainly that a sub-agent session's open question cannot be answered here", async () => {
    capturePollTimer();
    let streamCalls = 0;
    const stream = controllableSse();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        return jsonResponse([
          makeSession({
            hub_session_id: "hs_kid",
            session_id: "sess-kid",
            session_name: "kid",
            parent_hub_session_id: "hs_parent",
            run_state: "running",
          }),
        ]);
      }
      if (path === "/api/sessions/hs_kid/stream") {
        streamCalls += 1;
        return streamCalls === 1 ? stream.response : hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    stream.push(
      queueFrame(1, [
        { request_id: "req1", question: "Ship it?", options: ["Yes", "No"] },
      ]),
    );
    stream.push(promptFrame(2, "req1", "Ship it?", ["Yes", "No"]));
    await waitFor(() =>
      expect(
        document.querySelector("#ask-queue .ask-queue-note"),
      ).toHaveTextContent(
        "Sub-agent transcripts are view only; this question cannot be answered here.",
      ),
    );
    expect(document.querySelector("#ask-queue .ask-queue-actions")).toBeNull();
    stream.close();
  });
});

describe("a failed turn that waits", () => {
  const NOTE = "failed turn: next try 14:32 (UTC+08:00)";
  const cancelButton = () => document.querySelector("#cancel-btn");
  const note = () => document.querySelector("#failed-turn");

  // Session a, whose stream is fed by the test, and an idle session b.
  function renderWaiting(frames) {
    const pollTimer = capturePollTimer();
    const cancels = [];
    const encoder = new TextEncoder();
    let controller;
    let seq = 0;
    let session = {};
    const push = (kind, fields) =>
      controller.enqueue(encoder.encode(sseFrame(++seq, kind, fields)));
    const control = (payload) => controller.enqueue(encoder.encode(controlFrame(payload)));
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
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
      poll: () => pollTimer.pollFn(),
      push,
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
    expect(note()).toHaveAttribute("role", "status");
    expect(note()).not.toHaveTextContent(/^$/);
    expect(cancelButton()).not.toHaveAttribute("hidden");
    expect(cancelButton()).toHaveTextContent("Don't retry");
    expect(screen.queryByText(/Status \(idle\)/)).toBeNull();

    // The list is fetched anew every few seconds and knows nothing of it.
    page.setSession({ cwd: "/from/the/poll" });
    page.poll();
    await waitFor(() =>
      expect(document.querySelector("#active-sub")).toHaveTextContent("/from/the/poll"),
    );
    expect(note()).toHaveTextContent(NOTE);
    expect(cancelButton()).not.toHaveAttribute("hidden");

    await fireEvent.click(cancelButton());
    await waitFor(() => expect(page.cancels).toEqual(["POST"]));
    page.push("status_update", { run_state: "idle" });
    await waitFor(() => expect(cancelButton()).toHaveAttribute("hidden"));
    expect(note()).toHaveTextContent(/^$/);
  });

  it("has the plain Cancel again once the retry runs, and nothing after it", async () => {
    const page = renderWaiting(failed);
    await waitFor(() => expect(cancelButton()).toHaveTextContent("Don't retry"));
    page.setSession({ run_state: "running" });
    page.push("turn_start");
    await waitFor(() => expect(cancelButton()).toHaveTextContent("Cancel"));
    expect(cancelButton()).not.toHaveAttribute("hidden");
    expect(note()).toHaveTextContent(/^$/);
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
    await waitFor(() => expect(note()).toHaveTextContent(/^$/));
    expect(cancelButton()).toHaveTextContent("Cancel");
    expect(cancelButton()).not.toHaveAttribute("hidden");

    page.setSession({});
    page.poll();
    await waitFor(() => expect(note()).not.toHaveTextContent(/^$/));

    page.setSession({ connected: false });
    page.poll();
    await waitFor(() => expect(note()).toHaveTextContent(/^$/));
    expect(cancelButton()).toHaveAttribute("hidden");
  });

  it("offers nothing for another idle status with a detail", async () => {
    renderWaiting([["status_update", { run_state: "idle", detail: "resting" }]]);
    await waitFor(() =>
      expect(screen.getByText("Status (idle): resting")).toBeInTheDocument(),
    );
    expect(cancelButton()).toHaveAttribute("hidden");
    expect(note()).toHaveTextContent(/^$/);
  });

  it("does not carry it to another session", async () => {
    renderWaiting(failed);
    await waitFor(() => expect(cancelButton()).not.toHaveAttribute("hidden"));
    await fireEvent.click(screen.getByText("session b"));
    await waitFor(() =>
      expect(document.querySelector("#active-title")).toHaveTextContent("session b"),
    );
    expect(cancelButton()).toHaveAttribute("hidden");
    expect(note()).toHaveTextContent(/^$/);
  });

  it("forgets it when the hub starts the stream anew", async () => {
    const page = renderWaiting(failed);
    await waitFor(() => expect(cancelButton()).not.toHaveAttribute("hidden"));
    page.control({ type: "reset", stream_epoch: E2 });
    await waitFor(() => expect(cancelButton()).toHaveAttribute("hidden"));
  });
});
