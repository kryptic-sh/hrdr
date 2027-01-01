import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import App from "../src/App.svelte";
import {
  authResponse,
  capturePollTimer,
  errorResponse,
  hangingStreamResponse,
  installFetch,
  jsonResponse,
  makeSession,
  sseFrame,
  sseResponse,
} from "./helpers.js";

describe("hub question and composer behaviour", () => {
  it("keeps Cancel available while a question is open and dismisses it", async () => {
    capturePollTimer();
    const requests = [];
    installFetch((path, init) => {
      requests.push({ path, init });
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        return jsonResponse([makeSession({ run_state: "waiting_ask" })]);
      }
      if (path === "/api/sessions/hs_a/stream") {
        return sseResponse([
          sseFrame(1, "ask_prompt", {
            request_id: "req1",
            question: "Pick",
            options: ["A"],
          }),
        ]);
      }
      if (path === "/api/sessions/hs_a/ask/req1") return jsonResponse({ ok: true });
      if (path === "/api/sessions/hs_a/cancel") return jsonResponse({ ok: true });
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("Pick")).toBeInTheDocument());
    expect(document.querySelector("#cancel-btn")).not.toHaveAttribute("hidden");

    await fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    await waitFor(() =>
      expect(document.querySelector(".interactive-status")).toHaveTextContent(
        "Dismissed",
      ),
    );
    const reply = requests.find((r) => r.path === "/api/sessions/hs_a/ask/req1");
    expect(reply.init.method).toBe("POST");
    expect(JSON.parse(reply.init.body)).toEqual({
      option: null,
      chat_about_it: false,
    });
    for (const button of document.querySelectorAll(".interactive-actions button")) {
      expect(button).toBeDisabled();
    }

    await fireEvent.click(document.querySelector("#cancel-btn"));
    await waitFor(() =>
      expect(requests.some((r) => r.path === "/api/sessions/hs_a/cancel")).toBe(true),
    );
  });

  it("keeps the same text re-typed while a send is in flight", async () => {
    capturePollTimer();
    let finishPrompt;
    const inFlight = new Promise((resolve) => {
      finishPrompt = resolve;
    });
    const requests = [];
    installFetch((path) => {
      requests.push(path);
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") return hangingStreamResponse();
      if (path === "/api/sessions/hs_a/prompt") {
        return inFlight.then(() => jsonResponse({ ok: true }));
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "same text" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() =>
      expect(requests).toContain("/api/sessions/hs_a/prompt"),
    );
    // Re-type the exact same text while the first send is still in flight.
    await fireEvent.input(input, { target: { value: "same text" } });

    finishPrompt();
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    await waitFor(() =>
      expect(screen.getByText("same text")).toBeInTheDocument(),
    );
    expect(input).toHaveValue("same text");
  });

  it("fits the composer height to the height of the draft", async () => {
    capturePollTimer();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") return hangingStreamResponse();
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    const input = document.querySelector("#prompt-input");
    let scrollHeight = 40;
    Object.defineProperty(input, "scrollHeight", {
      configurable: true,
      get: () => scrollHeight,
    });

    await fireEvent.input(input, { target: { value: "one\ntwo" } });
    await waitFor(() => expect(input.style.height).toBe("40px"));

    scrollHeight = 90;
    await fireEvent.input(input, { target: { value: "one\ntwo\nthree" } });
    await waitFor(() => expect(input.style.height).toBe("90px"));

    scrollHeight = 40;
    await fireEvent.input(input, { target: { value: "" } });
    await waitFor(() => expect(input.style.height).toBe("40px"));
  });

  it("turns Send off while the browser is offline and back on when it returns", async () => {
    capturePollTimer();
    const prompts = [];
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") return hangingStreamResponse();
      if (path === "/api/sessions/hs_a/prompt") {
        prompts.push(JSON.parse(init.body));
        return jsonResponse({ ok: true });
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "held draft" } });

    window.dispatchEvent(new Event("offline"));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).toBeDisabled(),
    );
    expect(document.querySelector(".offline-hint")).toHaveTextContent(
      "Offline — sending is off until the connection returns.",
    );
    // The hint is a live region that stays in the page, so the change is read.
    expect(document.querySelector(".offline-hint")).toHaveAttribute(
      "role",
      "status",
    );
    // The phone hides that hint, so the announced transcript notice carries
    // the fact that sending is off too.
    const notice = document.querySelector('.notice-card[data-kind="offline"]');
    expect(notice).toHaveTextContent(
      "This browser is offline, so sending is off until the connection returns.",
    );
    expect(document.querySelector("#transcript").contains(notice)).toBe(true);
    // The draft stays editable and in the box while the browser is offline.
    expect(input).not.toBeDisabled();
    expect(input).toHaveValue("held draft");

    // Ctrl+Enter reaches the send with the button off: it refuses and says why.
    await fireEvent.keyDown(input, { key: "Enter", ctrlKey: true });
    await waitFor(() =>
      expect(document.querySelector("#toast")).toHaveTextContent(
        "This browser is offline; prompt not sent.",
      ),
    );
    expect(prompts).toEqual([]);

    window.dispatchEvent(new Event("online"));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );
    expect(document.querySelector(".offline-hint")).toBeNull();

    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() => expect(prompts).toEqual([{ text: "held draft" }]));
  });

  it("clears the session-load error once the hub answers again, and keeps a send failure", async () => {
    capturePollTimer();
    let sessionCalls = 0;
    let sessionsFail = true;
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        sessionCalls += 1;
        return sessionsFail ? errorResponse(500) : jsonResponse([makeSession()]);
      }
      if (path === "/api/sessions/hs_a/stream") return hangingStreamResponse();
      if (path === "/api/sessions/hs_a/prompt") {
        return jsonResponse({ ok: false, error: "boom" });
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(document.querySelector("#toast")).toHaveTextContent(
        "Failed to load sessions: HTTP 500",
      ),
    );

    // The hub is back: the next successful list clears the outage's toast.
    sessionsFail = false;
    await fireEvent.click(document.querySelector("#refresh-btn"));
    await waitFor(() => expect(sessionCalls).toBe(2));
    await waitFor(() =>
      expect(document.querySelector("#toast")).toHaveTextContent(/^$/),
    );

    // A send failure is the reader's to act on: a refresh that succeeds
    // leaves it on the page.
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "will fail" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() =>
      expect(document.querySelector("#toast")).toHaveTextContent("Send failed: boom"),
    );
    await fireEvent.click(document.querySelector("#refresh-btn"));
    await waitFor(() => expect(sessionCalls).toBe(3));
    expect(document.querySelector("#toast")).toHaveTextContent("Send failed: boom");
    // The refused prompt's row went with its claim.
    expect(document.querySelectorAll(".msg-user")).toHaveLength(0);
  });

  it("tells the reader how to start when no session is connected", async () => {
    capturePollTimer();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([]);
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(
        document.querySelector('.notice-card[data-kind="no-session"]'),
      ).toBeInTheDocument(),
    );
    const notice = document.querySelector('.notice-card[data-kind="no-session"]');
    expect(notice).toHaveTextContent("No session selected.");
    expect(notice).toHaveTextContent("Pick one under Sessions");
    expect(notice).toHaveTextContent("/remote-control on");
  });
});
