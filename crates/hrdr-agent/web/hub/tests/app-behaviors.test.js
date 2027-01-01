import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import App from "../src/App.svelte";
import {
  authResponse,
  capturePollTimer,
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
});
