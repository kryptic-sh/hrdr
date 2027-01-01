import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import App from "../src/App.svelte";
import {
  authResponse,
  capturePollTimer,
  controllableSse,
  installFetch,
  jsonResponse,
  makeSession,
  sseFrame,
} from "./helpers.js";

// One session, `hs_a`, whose stream the test pushes frames into; `onPrompt`
// answers the prompt POST (a plain ok without it).
function installPage(stream, onPrompt) {
  capturePollTimer();
  installFetch((path, init) => {
    if (path === "/api/auth") return authResponse("bearer");
    if (path === "/api/sessions") return jsonResponse([makeSession()]);
    if (path === "/api/sessions/hs_a/stream") return stream.response;
    if (path === "/api/sessions/hs_a/prompt") {
      return onPrompt ? onPrompt(init) : jsonResponse({ ok: true });
    }
    throw new Error("unexpected fetch " + path);
  });
}

// The queued prompts on the page: each one's text and its badge.
function queuedItems() {
  return Array.from(document.querySelectorAll(".msg-queued")).map((el) => {
    const badge = el.querySelector(".queued-badge")?.textContent.trim() ?? "";
    const whole = (el.textContent ?? "").trim();
    return {
      text: whole.slice(0, whole.length - badge.length).trim(),
      badge,
      user: el.classList.contains("queued-user"),
    };
  });
}

// The user prompts on the page.
function userMessages() {
  return Array.from(document.querySelectorAll(".msg-user")).map((el) =>
    el.textContent.trim(),
  );
}

async function ready() {
  await waitFor(() =>
    expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
  );
}

describe("hub queued prompts", () => {
  it("draws a queued prompt from the status, and takes it away as its turn drains it", async () => {
    const stream = controllableSse();
    installPage(stream);
    render(App);
    await ready();

    // Sent into a running turn: the session reports it queued, before its turn.
    stream.push(sseFrame(1, "turn_start"));
    stream.push(
      sseFrame(2, "status_update", {
        run_state: "running",
        queued: [{ text: "typed mid-turn", origin: "user" }],
      }),
    );
    await waitFor(() =>
      expect(queuedItems()).toEqual([
        { text: "typed mid-turn", badge: "Queued", user: true },
      ]),
    );
    // It is a queued item, not the user prompt of a turn that has not begun.
    expect(document.querySelectorAll(".msg-user")).toHaveLength(0);

    // The turn drains it at its next round boundary: the prompt is history now
    // and the status that says so clears the queued item.
    stream.push(sseFrame(3, "user_message", { text: "typed mid-turn" }));
    stream.push(sseFrame(4, "status_update", { run_state: "running", queued: [] }));
    await waitFor(() => expect(queuedItems()).toEqual([]));
    await waitFor(() =>
      expect(Array.from(document.querySelectorAll(".msg-user")).map((el) => el.textContent.trim())).toEqual([
        "typed mid-turn",
      ]),
    );
  });

  it("draws a prompt sent from the page once while the session queues it, and as history when its turn starts", async () => {
    const stream = controllableSse();
    installPage(stream);
    render(App);
    await ready();

    // Sent into a running turn: the POST answers, so the page draws the prompt
    // at once, before the session's status has anything to say about it.
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "hello" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() =>
      expect(
        Array.from(document.querySelectorAll(".msg-user")).map((el) =>
          el.textContent.trim(),
        ),
      ).toEqual(["hello"]),
    );

    // The session queued it: the queued item is that prompt's one row now.
    stream.push(
      sseFrame(1, "status_update", {
        run_state: "running",
        queued: [{ text: "hello", origin: "user" }],
      }),
    );
    await waitFor(() =>
      expect(queuedItems()).toEqual([
        { text: "hello", badge: "Queued", user: true },
      ]),
    );
    expect(
      Array.from(document.querySelectorAll(".msg-user")).map((el) =>
        el.textContent.trim(),
      ),
    ).toEqual([]);

    // Its turn starts and the echo names it as history: one `user` item again,
    // and the queued item is gone.
    stream.push(sseFrame(2, "user_message", { text: "hello" }));
    stream.push(sseFrame(3, "status_update", { run_state: "running", queued: [] }));
    await waitFor(() =>
      expect(
        Array.from(document.querySelectorAll(".msg-user")).map((el) =>
          el.textContent.trim(),
        ),
      ).toEqual(["hello"]),
    );
    expect(queuedItems()).toEqual([]);
  });

  it("labels each origin its own way and keeps a peer or tool report out of the prompt look", async () => {
    const stream = controllableSse();
    installPage(stream);
    render(App);
    await ready();

    stream.push(
      sseFrame(1, "status_update", {
        run_state: "running",
        queued: [
          { text: "from a peer", origin: "peer" },
          { text: "a task report", origin: "tool" },
          { text: "The user set the goal: ship", origin: "system" },
        ],
      }),
    );
    await waitFor(() =>
      expect(queuedItems()).toEqual([
        { text: "from a peer", badge: "Queued peer", user: false },
        { text: "a task report", badge: "Queued tool result", user: false },
        { text: "The user set the goal: ship", badge: "Queued", user: false },
      ]),
    );
  });

  it("keeps one item per prompt while the queue only grows, and drops the tail a cancel discarded", async () => {
    const stream = controllableSse();
    installPage(stream);
    render(App);
    await ready();

    stream.push(
      sseFrame(1, "status_update", {
        run_state: "running",
        queued: [{ text: "first", origin: "user" }],
      }),
    );
    await waitFor(() =>
      expect(queuedItems().map((item) => item.text)).toEqual(["first"]),
    );
    stream.push(
      sseFrame(2, "status_update", {
        run_state: "running",
        queued: [
          { text: "first", origin: "user" },
          { text: "second", origin: "user" },
        ],
      }),
    );
    await waitFor(() =>
      expect(queuedItems().map((item) => item.text)).toEqual(["first", "second"]),
    );

    // A cancel discards the user's queued prompts: the status says the queue is
    // empty and both go.
    stream.push(
      sseFrame(3, "status_update", {
        run_state: "idle",
        detail: "cancelled active model turn; discarded 2 queued message(s)",
        queued: [],
      }),
    );
    await waitFor(() => expect(queuedItems()).toEqual([]));
  });

  it("draws one row when the same text is sent again after a cancel discarded its queue", async () => {
    const stream = controllableSse();
    installPage(stream);
    render(App);
    await ready();

    // (1) A prompt sent into the running turn is queued behind it: its queued
    // item is the one row the page shows.
    stream.push(sseFrame(1, "turn_start"));
    stream.push(sseFrame(2, "status_update", { run_state: "running", queued: [] }));
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "fix the tests" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    stream.push(
      sseFrame(3, "status_update", {
        run_state: "running",
        queued: [{ text: "fix the tests", origin: "user" }],
      }),
    );
    await waitFor(() =>
      expect(queuedItems()).toEqual([
        { text: "fix the tests", badge: "Queued", user: true },
      ]),
    );
    expect(userMessages()).toEqual([]);

    // (2) A cancel discards the queue before any echo: the queued item goes, and
    // the send's claim on a `user` item goes with it.
    stream.push(
      sseFrame(4, "status_update", {
        run_state: "idle",
        detail: "cancelled active model turn; discarded 1 queued message(s)",
        queued: [],
      }),
    );
    await waitFor(() => expect(queuedItems()).toEqual([]));

    // (3) The same text sent again is a prompt of its own: its echo draws no
    // second row.
    await fireEvent.input(input, { target: { value: "fix the tests" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() => expect(userMessages()).toEqual(["fix the tests"]));
    stream.push(sseFrame(5, "user_message", { text: "fix the tests" }));
    stream.push(sseFrame(6, "text_delta", { text: "on it" }));
    await waitFor(() => expect(screen.getByText("on it")).toBeInTheDocument());
    expect(userMessages()).toEqual(["fix the tests"]);
    expect(queuedItems()).toEqual([]);
  });

  it("draws one row when the same text is sent in another session", async () => {
    capturePollTimer();
    const first = controllableSse();
    const second = controllableSse();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        return jsonResponse([
          makeSession({ session_name: "alpha" }),
          makeSession({
            hub_session_id: "hs_b",
            session_id: "sess-b",
            session_name: "beta",
          }),
        ]);
      }
      if (path === "/api/sessions/hs_a/stream") return first.response;
      if (path === "/api/sessions/hs_b/stream") return second.response;
      if (
        path === "/api/sessions/hs_a/prompt" ||
        path === "/api/sessions/hs_b/prompt"
      ) {
        return jsonResponse({ ok: true });
      }
      throw new Error("unexpected fetch " + path);
    });
    render(App);
    await ready();

    // (1) Queued behind alpha's running turn: the claim on its row is undrawn
    // and bound to alpha.
    first.push(sseFrame(1, "turn_start"));
    first.push(sseFrame(2, "status_update", { run_state: "running", queued: [] }));
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "fix the tests" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    first.push(
      sseFrame(3, "status_update", {
        run_state: "running",
        queued: [{ text: "fix the tests", origin: "user" }],
      }),
    );
    await waitFor(() =>
      expect(queuedItems()).toEqual([
        { text: "fix the tests", badge: "Queued", user: true },
      ]),
    );

    // (2) Switch to beta before alpha drains: alpha's claim cannot follow.
    await fireEvent.click(screen.getByRole("button", { name: /beta/ }));
    await waitFor(() => expect(queuedItems()).toEqual([]));

    // (3) The same text sent in beta draws its own row once its echo lands.
    await fireEvent.input(input, { target: { value: "fix the tests" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() => expect(userMessages()).toEqual(["fix the tests"]));
    second.push(sseFrame(4, "user_message", { text: "fix the tests" }));
    second.push(sseFrame(5, "text_delta", { text: "on it" }));
    await waitFor(() => expect(screen.getByText("on it")).toBeInTheDocument());
    expect(userMessages()).toEqual(["fix the tests"]);
  });

  it("drops the queued row a send the hub refuses stood behind", async () => {
    const stream = controllableSse();
    let finishPrompt;
    const promptInFlight = new Promise((resolve) => {
      finishPrompt = resolve;
    });
    installPage(stream, () =>
      promptInFlight.then(() => jsonResponse({ ok: false, error: "nope" })),
    );
    render(App);
    await ready();

    stream.push(sseFrame(1, "turn_start"));
    stream.push(sseFrame(2, "status_update", { run_state: "running", queued: [] }));
    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "fix the tests" } });
    await fireEvent.click(screen.getByRole("button", { name: "Send" }));
    // The session queued it: its queued item is the one row the page shows.
    stream.push(
      sseFrame(3, "status_update", {
        run_state: "running",
        queued: [{ text: "fix the tests", origin: "user" }],
      }),
    );
    await waitFor(() =>
      expect(queuedItems()).toEqual([
        { text: "fix the tests", badge: "Queued", user: true },
      ]),
    );
    expect(userMessages()).toEqual([]);

    // The POST is refused, so the queue row standing in for this send is no
    // prompt of the page's: it goes with the claim, and nothing else draws.
    finishPrompt();
    await waitFor(() =>
      expect(document.querySelector("#toast")).toHaveTextContent(
        "Send failed: nope",
      ),
    );
    expect(queuedItems()).toEqual([]);
    expect(userMessages()).toEqual([]);
  });

  it("shows no queued item for a status that carries no queue at all", async () => {
    const stream = controllableSse();
    installPage(stream);
    render(App);
    await ready();

    stream.push(
      sseFrame(1, "status_update", {
        run_state: "running",
        queued: [{ text: "typed mid-turn", origin: "user" }],
      }),
    );
    await waitFor(() => expect(queuedItems()).toHaveLength(1));

    // A node that never reports a queue (an older build) sends the field not at
    // all; the status still clears what an earlier one put up.
    stream.push(sseFrame(2, "status_update", { run_state: "running" }));
    await waitFor(() => expect(queuedItems()).toEqual([]));
  });
});
