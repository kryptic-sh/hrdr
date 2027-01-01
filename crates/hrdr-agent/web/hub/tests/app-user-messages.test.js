import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import App from "../src/App.svelte";
import {
  authResponse,
  capturePollTimer,
  controllableSse,
  controlFrame,
  E2,
  hangingStreamResponse,
  installFetch,
  jsonResponse,
  makeSession,
  sseFrame,
  sseResponse,
} from "./helpers.js";

// One session, `hs_a`: its stream is what `stream(call)` returns for each
// connection, and its prompt POST answers through `onPrompt` (a plain ok by
// default).
function installPage(stream, onPrompt) {
  capturePollTimer();
  let streamCalls = 0;
  installFetch((path, init) => {
    if (path === "/api/auth") return authResponse("bearer");
    if (path === "/api/sessions") return jsonResponse([makeSession()]);
    if (path === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      return stream(streamCalls);
    }
    if (path === "/api/sessions/hs_a/prompt") {
      return onPrompt ? onPrompt(init) : jsonResponse({ ok: true });
    }
    throw new Error("unexpected fetch " + path);
  });
}

async function sendPrompt(text) {
  const input = document.querySelector("#prompt-input");
  await waitFor(() => expect(input).not.toBeDisabled());
  await fireEvent.input(input, { target: { value: text } });
  await fireEvent.click(screen.getByRole("button", { name: "Send" }));
}

function userItems() {
  return Array.from(document.querySelectorAll(".msg-user")).map((el) =>
    el.textContent.trim(),
  );
}

describe("hub user messages", () => {
  it("renders a user_message from the stream as one user item", async () => {
    const stream = controllableSse();
    installPage(() => stream.response);
    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );

    stream.push(sseFrame(1, "user_message", { text: "typed in the tui" }));
    await waitFor(() => expect(userItems()).toEqual(["typed in the tui"]));
  });

  it("draws a hub-sent prompt once when its echo arrives before the send answers", async () => {
    const stream = controllableSse();
    let finishPrompt;
    const promptInFlight = new Promise((resolve) => {
      finishPrompt = resolve;
    });
    installPage(
      () => stream.response,
      () => promptInFlight.then(() => jsonResponse({ ok: true })),
    );
    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );

    await sendPrompt("ship it");
    // The session's own user_message beats the POST response.
    stream.push(sseFrame(1, "user_message", { text: "ship it" }));
    await waitFor(() => expect(userItems()).toEqual(["ship it"]));

    finishPrompt();
    await waitFor(() =>
      expect(document.querySelector("#prompt-input")).toHaveValue(""),
    );
    // The answered send drew nothing more: the echo already was that prompt.
    expect(userItems()).toEqual(["ship it"]);
  });

  it("draws the user's own prompt before the hub has answered", async () => {
    const stream = controllableSse();
    let finishPrompt;
    const promptInFlight = new Promise((resolve) => {
      finishPrompt = resolve;
    });
    installPage(
      () => stream.response,
      () => promptInFlight.then(() => jsonResponse({ ok: true })),
    );
    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );

    await sendPrompt("ship it");
    // The POST is still unanswered, and the prompt is already on the page.
    await waitFor(() => expect(userItems()).toEqual(["ship it"]));

    finishPrompt();
    await waitFor(() =>
      expect(document.querySelector("#prompt-input")).toHaveValue(""),
    );
    // Its echo binds to the one row the send drew.
    stream.push(sseFrame(1, "user_message", { text: "ship it" }));
    stream.push(sseFrame(2, "turn_start"));
    await waitFor(() =>
      expect(document.querySelector(".turn-divider")).toHaveTextContent(
        "Turn started",
      ),
    );
    expect(userItems()).toEqual(["ship it"]);
  });

  it("keeps the claim of a send still in flight across a stream reset", async () => {
    const stream = controllableSse();
    let finishPrompt;
    const promptInFlight = new Promise((resolve) => {
      finishPrompt = resolve;
    });
    installPage(
      () => stream.response,
      () => promptInFlight.then(() => jsonResponse({ ok: true })),
    );
    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );

    await sendPrompt("ship it");
    // The echo beats the POST's answer and binds to the row the send drew.
    stream.push(sseFrame(1, "user_message", { text: "ship it" }));
    await waitFor(() => expect(userItems()).toEqual(["ship it"]));

    // The hub restarts while the send is on its way: the transcript goes, and
    // the send's own item goes with it.
    stream.push(
      controlFrame({
        type: "reset",
        stream_epoch: E2,
        oldest_seq: 1,
        latest_seq: 1,
      }),
    );
    await waitFor(() => expect(userItems()).toEqual([]));

    // The answer draws it again, and the replayed echo adds no second row.
    finishPrompt();
    await waitFor(() => expect(userItems()).toEqual(["ship it"]));
    stream.push(sseFrame(1, "user_message", { text: "ship it" }, E2));
    stream.push(sseFrame(2, "turn_start", {}, E2));
    await waitFor(() =>
      expect(document.querySelector(".turn-divider")).toHaveTextContent(
        "Turn started",
      ),
    );
    expect(userItems()).toEqual(["ship it"]);
  });

  it("takes the row it drew back when the hub refuses the prompt", async () => {
    const stream = controllableSse();
    installPage(() => stream.response, () =>
      jsonResponse({ ok: false, error: "nope" }),
    );
    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );

    await sendPrompt("refused text");
    await waitFor(() =>
      expect(document.querySelector("#toast")).toHaveTextContent(
        "Send failed: nope",
      ),
    );
    expect(userItems()).toEqual([]);
    // The text stayed in the box for another try.
    expect(document.querySelector("#prompt-input")).toHaveValue("refused text");
  });

  it("keeps one item when a hub-sent prompt's echo arrives after the send answers", async () => {
    const stream = controllableSse();
    installPage(() => stream.response);
    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );

    await sendPrompt("hello hub");
    await waitFor(() => expect(userItems()).toEqual(["hello hub"]));

    stream.push(sseFrame(1, "user_message", { text: "hello hub" }));
    stream.push(sseFrame(2, "turn_start"));
    await waitFor(() =>
      expect(document.querySelector(".turn-divider")).toHaveTextContent(
        "Turn started",
      ),
    );
    expect(userItems()).toEqual(["hello hub"]);
  });

  it("puts a user message ahead of the turn divider that arrived before it", async () => {
    const stream = controllableSse();
    installPage(() => stream.response);
    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );

    // The session uploads `turn_start` before the opener's `user_message`, so a
    // replayed turn arrives in that order.
    stream.push(sseFrame(1, "turn_start"));
    stream.push(sseFrame(2, "user_message", { text: "replayed opener" }));
    await waitFor(() => expect(userItems()).toEqual(["replayed opener"]));
    const order = Array.from(
      document.querySelectorAll(".msg-user, .turn-divider"),
    ).map((el) => (el.classList.contains("msg-user") ? "user" : "divider"));
    expect(order).toEqual(["user", "divider"]);
  });

  it("keeps a second prompt sent into a running turn under that turn's divider", async () => {
    const stream = controllableSse();
    installPage(() => stream.response);
    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );

    await sendPrompt("first prompt");
    stream.push(sseFrame(1, "turn_start"));
    await waitFor(() =>
      expect(document.querySelector(".turn-divider")).toHaveTextContent(
        "Turn started",
      ),
    );

    // Sent while that turn runs and before any output: the divider above is
    // the first prompt's, so this one belongs under it.
    await sendPrompt("second prompt");
    await waitFor(() =>
      expect(userItems()).toEqual(["first prompt", "second prompt"]),
    );
    const order = Array.from(
      document.querySelectorAll(".msg-user, .turn-divider"),
    ).map((el) => (el.classList.contains("msg-user") ? "user" : "divider"));
    expect(order).toEqual(["user", "divider", "user"]);
  });

  it("draws the same text again once the turn that claimed it has ended", async () => {
    const stream = controllableSse();
    installPage(() => stream.response);
    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );

    // A prompt sent here whose echo never arrives draws its own item and keeps
    // the claim open.
    await sendPrompt("ship it");
    await waitFor(() => expect(userItems()).toEqual(["ship it"]));

    // The turn it started ends without an echo, releasing the claim; the same
    // text echoing later — typed in the TUI — is a prompt of its own.
    stream.push(sseFrame(1, "turn_start"));
    stream.push(sseFrame(2, "text_delta", { text: "hello" }));
    stream.push(sseFrame(3, "turn_end"));
    stream.push(sseFrame(4, "user_message", { text: "ship it" }));
    await waitFor(() => expect(screen.getByText("hello")).toBeInTheDocument());
    await waitFor(() => expect(userItems()).toEqual(["ship it", "ship it"]));
  });

  it("shows a replayed user message after switching away and back", async () => {
    capturePollTimer();
    const streamCalls = { hs_a: 0, hs_b: 0 };
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        return jsonResponse([
          makeSession({ session_name: "alpha" }),
          makeSession({ hub_session_id: "hs_b", session_name: "beta" }),
        ]);
      }
      if (path === "/api/sessions/hs_a/stream") {
        streamCalls.hs_a += 1;
        if (streamCalls.hs_a === 2) {
          return sseResponse([
            sseFrame(1, "user_message", { text: "hello replay" }),
          ]);
        }
        return hangingStreamResponse();
      }
      if (path === "/api/sessions/hs_b/stream") {
        streamCalls.hs_b += 1;
        return hangingStreamResponse();
      }
      if (path === "/api/sessions/hs_a/prompt") return jsonResponse({ ok: true });
      throw new Error("unexpected fetch " + path);
    });
    render(App);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Send" })).not.toBeDisabled(),
    );

    await sendPrompt("hello replay");
    await waitFor(() => expect(userItems()).toEqual(["hello replay"]));

    // Away and back: the transcript is rebuilt from the hub's replay, which
    // now carries the prompt as a stored user_message.
    await clickSessionNamed("beta");
    await waitFor(() => expect(streamCalls.hs_b).toBe(1));
    await waitFor(() => expect(userItems()).toEqual([]));
    await clickSessionNamed("alpha");
    await waitFor(() => expect(userItems()).toEqual(["hello replay"]));
  });
});

async function clickSessionNamed(name) {
  let row = null;
  await waitFor(() => {
    row = screen.getByRole("button", { name: new RegExp(name) });
    expect(row).toBeInTheDocument();
  });
  return fireEvent.click(row);
}
