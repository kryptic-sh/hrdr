import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it, vi } from "vitest";
import App from "../src/App.svelte";
import {
  authResponse,
  capturePollTimer,
  hangingStreamResponse,
  installFetch,
  jsonResponse,
  makeSession,
} from "./helpers.js";

function stubPointer(desktop) {
  vi.stubGlobal("matchMedia", (query) => ({ matches: desktop, media: query }));
}

async function renderComposer({ desktop = true } = {}) {
  capturePollTimer();
  stubPointer(desktop);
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
  return { input, prompts };
}

async function typePrompts(input, value) {
  await fireEvent.input(input, { target: { value } });
  input.setSelectionRange(value.length, value.length);
}

function press(input, init) {
  const event = new KeyboardEvent("keydown", {
    bubbles: true,
    cancelable: true,
    ...init,
  });
  input.dispatchEvent(event);
  return event;
}

describe("hub composer desktop key bindings", () => {
  it("sends on plain Enter for a desktop keyboard", async () => {
    const { input, prompts } = await renderComposer();
    expect(document.querySelector(".shortcut-hint")).toHaveTextContent(
      "Enter to send",
    );
    await typePrompts(input, "hello");
    const event = press(input, { key: "Enter" });
    expect(event.defaultPrevented).toBe(true);
    await waitFor(() => expect(prompts).toEqual([{ text: "hello" }]));
    await waitFor(() => expect(input).toHaveValue(""));
  });

  it("leaves Shift+Enter without a pending backslash to the browser", async () => {
    const { input, prompts } = await renderComposer();
    await typePrompts(input, "one");
    expect(
      press(input, { key: "Enter", shiftKey: true }).defaultPrevented,
    ).toBe(false);
    expect(prompts).toEqual([]);
    expect(input).toHaveValue("one");
  });

  it("inserts a newline on Alt+Enter without sending", async () => {
    const { input, prompts } = await renderComposer();
    await typePrompts(input, "one");
    expect(press(input, { key: "Enter", altKey: true }).defaultPrevented).toBe(
      true,
    );
    await waitFor(() => expect(input).toHaveValue("one\n"));
    await waitFor(() => expect(input.selectionStart).toBe(4));
    expect(prompts).toEqual([]);
  });

  it("turns a trailing backslash plus Enter into a newline", async () => {
    const { input, prompts } = await renderComposer();
    await typePrompts(input, "path \\");
    expect(press(input, { key: "Enter" }).defaultPrevented).toBe(true);
    await waitFor(() => expect(input).toHaveValue("path \n"));
    expect(input.selectionStart).toBe(6);
    expect(prompts).toEqual([]);
  });

  it("keeps the caret at a mid-text backslash newline", async () => {
    const { input, prompts } = await renderComposer();
    await fireEvent.input(input, { target: { value: "a\\bc" } });
    input.setSelectionRange(2, 2);
    expect(press(input, { key: "Enter" }).defaultPrevented).toBe(true);
    await waitFor(() => expect(input).toHaveValue("a\nbc"));
    await waitFor(() => expect(input.selectionStart).toBe(2));
    expect(prompts).toEqual([]);
  });

  it("sends on Ctrl+Enter and Cmd+Enter", async () => {
    const { input, prompts } = await renderComposer();
    await typePrompts(input, "ctrl");
    expect(press(input, { key: "Enter", ctrlKey: true }).defaultPrevented).toBe(
      true,
    );
    await waitFor(() => expect(prompts).toEqual([{ text: "ctrl" }]));
    await waitFor(() => expect(input).toHaveValue(""));

    await typePrompts(input, "meta");
    expect(press(input, { key: "Enter", metaKey: true }).defaultPrevented).toBe(
      true,
    );
    await waitFor(() =>
      expect(prompts).toEqual([{ text: "ctrl" }, { text: "meta" }]),
    );
  });

  it("ignores Enter while an IME is composing", async () => {
    const { input, prompts } = await renderComposer();
    await typePrompts(input, "composing");
    expect(
      press(input, { key: "Enter", isComposing: true }).defaultPrevented,
    ).toBe(false);
    const legacy = new KeyboardEvent("keydown", {
      key: "Enter",
      bubbles: true,
      cancelable: true,
    });
    Object.defineProperty(legacy, "keyCode", { value: 229 });
    input.dispatchEvent(legacy);
    expect(legacy.defaultPrevented).toBe(false);
    expect(prompts).toEqual([]);
    expect(input).toHaveValue("composing");
  });

  it("sends nothing on Enter with an empty composer", async () => {
    const { input, prompts } = await renderComposer();
    expect(press(input, { key: "Enter" }).defaultPrevented).toBe(true);
    await waitFor(() => expect(prompts).toEqual([]));
    expect(input).toHaveValue("");
  });

  it("keeps the touch keyboard's Enter as a newline", async () => {
    const { input, prompts } = await renderComposer({ desktop: false });
    expect(document.querySelector(".shortcut-hint")).toHaveTextContent(
      "Ctrl/Cmd+Enter to send",
    );
    await typePrompts(input, "touch");
    expect(press(input, { key: "Enter" }).defaultPrevented).toBe(false);
    expect(
      press(input, { key: "Enter", shiftKey: true }).defaultPrevented,
    ).toBe(false);
    expect(prompts).toEqual([]);

    expect(press(input, { key: "Enter", ctrlKey: true }).defaultPrevented).toBe(
      true,
    );
    await waitFor(() => expect(prompts).toEqual([{ text: "touch" }]));
  });

  it("leaves browser-reserved chords alone", async () => {
    const { input, prompts } = await renderComposer();
    await typePrompts(input, "draft");
    for (const init of [
      { key: "c", ctrlKey: true },
      { key: "v", metaKey: true },
      { key: "q", ctrlKey: true },
      { key: "l", ctrlKey: true },
      { key: "w", ctrlKey: true },
      { key: "r", metaKey: true },
    ]) {
      expect(press(input, init).defaultPrevented).toBe(false);
    }
    expect(prompts).toEqual([]);
    expect(input).toHaveValue("draft");
  });
});
