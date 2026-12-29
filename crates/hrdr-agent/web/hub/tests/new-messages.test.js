import { fireEvent, render, waitFor } from "@testing-library/svelte";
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

// Geometry the windowing and the stick-to-bottom logic read: jsdom has no
// layout, so scrollHeight/clientHeight/scrollTop are defined by hand.
function defineTranscriptGeometry(element, { clientHeight, scrollHeight, scrollTop }) {
  let top = scrollTop;
  Object.defineProperty(element, "clientHeight", {
    configurable: true,
    value: clientHeight,
  });
  Object.defineProperty(element, "scrollHeight", {
    configurable: true,
    get: () => scrollHeight,
  });
  Object.defineProperty(element, "scrollTop", {
    configurable: true,
    get: () => top,
    set: (value) => {
      top = value;
    },
  });
  return {
    get scrollTop() {
      return top;
    },
  };
}

function scrollTranscript(transcript, top, direction) {
  const wheel = new Event("wheel", { bubbles: true });
  Object.defineProperty(wheel, "deltaY", { value: direction === "up" ? -120 : 120 });
  transcript.dispatchEvent(wheel);
  transcript.scrollTop = top;
  transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
}

function installPage(stream) {
  capturePollTimer();
  let streamCalls = 0;
  installFetch((path, init) => {
    if (path === "/api/auth") return authResponse("bearer");
    if (path === "/api/sessions") return jsonResponse([makeSession()]);
    if (path === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      if (streamCalls === 1) return stream.response;
      return { ...stream.response, body: null };
    }
    if (path === "/api/sessions/hs_a/prompt") {
      expect(JSON.parse(init.body).text).toBe("hello");
      return jsonResponse({ ok: true });
    }
    throw new Error("unexpected fetch " + path);
  });
  return {
    getStreamCalls: () => streamCalls,
  };
}

const geometry = () => ({
  clientHeight: 400,
  scrollHeight: 3000,
  scrollTop: 0,
});

// Mount, wait until the session is selected and its stream is live — the
// first selection resets the view, so a gesture before it would be wiped —
// and settle one notice at the bottom before the test scrolls anywhere.
async function mountSettled(stream) {
  const page = installPage(stream);
  render(App);
  await waitFor(() => expect(page.getStreamCalls()).toBe(1));
  const transcript = document.querySelector("#transcript");
  const view = defineTranscriptGeometry(transcript, geometry());
  stream.push(sseFrame(1, "notice", { message: "first" }));
  await waitFor(() => expect(document.querySelector(".notice-card")).not.toBeNull());
  await waitFor(() => expect(view.scrollTop).toBe(3000));
  return { transcript, view };
}

describe('"↓ New" button', () => {
  it("appears when content arrives while scrolled up and jumps to the bottom", async () => {
    const stream = controllableSse();
    const { transcript, view } = await mountSettled(stream);

    // At the bottom, new content follows without a button. Wait for the
    // frame itself: the scroll below must not race it.
    stream.push(sseFrame(2, "notice", { message: "second" }));
    await waitFor(() =>
      expect(document.querySelectorAll(".notice-card").length).toBe(2),
    );
    await waitFor(() => expect(view.scrollTop).toBe(3000));
    expect(document.querySelector(".new-messages-btn")).toBeNull();

    // Scroll up: still nothing new below.
    scrollTranscript(transcript, 500, "up");
    await waitFor(() => expect(view.scrollTop).toBe(500));
    expect(document.querySelector(".new-messages-btn")).toBeNull();

    // Something new arrives below.
    stream.push(sseFrame(3, "text_delta", { text: "late text" }));
    await waitFor(() =>
      expect(document.querySelector(".new-messages-btn")).not.toBeNull(),
    );
    const button = document.querySelector(".new-messages-btn");
    expect(button.textContent).toContain("↓ New");
    // The polite status line speaks with the button, for screen readers.
    const status = document.querySelector('.new-messages-status[role="status"]');
    expect(status.textContent.trim()).toBe("New messages below");

    // The button brings the reader to the bottom and goes away.
    await fireEvent.click(button);
    await waitFor(() => expect(view.scrollTop).toBe(3000));
    await waitFor(() => expect(document.querySelector(".new-messages-btn")).toBeNull());
    // The same region, emptied: it is there before it has something to say.
    expect(document.querySelector('.new-messages-status[role="status"]')).toBe(status);
    expect(status.textContent.trim()).toBe("");
  });

  it("goes away when the reader scrolls down themselves, and comes back for new content", async () => {
    const stream = controllableSse();
    const { transcript, view } = await mountSettled(stream);

    scrollTranscript(transcript, 500, "up");
    await waitFor(() => expect(view.scrollTop).toBe(500));
    stream.push(sseFrame(2, "text_delta", { text: "late one" }));
    await waitFor(() =>
      expect(document.querySelector(".new-messages-btn")).not.toBeNull(),
    );

    // Scrolling down (not yet to the bottom) dismisses it.
    scrollTranscript(transcript, 900, "down");
    await waitFor(() =>
      expect(document.querySelector(".new-messages-btn")).toBeNull(),
    );

    // Still scrolled up, so the next arrival offers the jump again.
    stream.push(sseFrame(3, "text_delta", { text: " later one" }));
    await waitFor(() =>
      expect(document.querySelector(".new-messages-btn")).not.toBeNull(),
    );
    expect(view.scrollTop).toBe(900);
  });

  it("stays away for the page's own notice about the connection", async () => {
    const stream = controllableSse();
    const { transcript, view } = await mountSettled(stream);

    scrollTranscript(transcript, 500, "up");
    await waitFor(() => expect(view.scrollTop).toBe(500));
    window.dispatchEvent(new Event("offline"));
    await waitFor(() =>
      expect(document.querySelector('[data-kind="offline"]')).not.toBeNull(),
    );
    expect(document.querySelector(".new-messages-btn")).toBeNull();

    window.dispatchEvent(new Event("online"));
    await waitFor(() =>
      expect(document.querySelector('[data-kind="offline"]')).toBeNull(),
    );
    expect(document.querySelector(".new-messages-btn")).toBeNull();
  });

  it("hands its focus to the transcript when it goes away", async () => {
    const stream = controllableSse();
    const { transcript, view } = await mountSettled(stream);
    const raise = async (seq) => {
      scrollTranscript(transcript, 500, "up");
      await waitFor(() => expect(view.scrollTop).toBe(500));
      stream.push(sseFrame(seq, "text_delta", { text: "late" }));
      await waitFor(() =>
        expect(document.querySelector(".new-messages-btn")).not.toBeNull(),
      );
      const button = document.querySelector(".new-messages-btn");
      button.focus();
      expect(document.activeElement).toBe(button);
      return button;
    };

    // Pressed.
    await fireEvent.click(await raise(2));
    await waitFor(() => expect(document.querySelector(".new-messages-btn")).toBeNull());
    expect(document.activeElement).toBe(transcript);

    // Gone by itself: the reader scrolls down.
    await raise(3);
    scrollTranscript(transcript, 900, "down");
    await waitFor(() => expect(document.querySelector(".new-messages-btn")).toBeNull());
    expect(document.activeElement).toBe(transcript);
  });

  it("sending a prompt goes to the bottom", async () => {
    const stream = controllableSse();
    const { transcript, view } = await mountSettled(stream);

    scrollTranscript(transcript, 500, "up");
    await waitFor(() => expect(view.scrollTop).toBe(500));
    stream.push(sseFrame(2, "text_delta", { text: "late" }));
    await waitFor(() =>
      expect(document.querySelector(".new-messages-btn")).not.toBeNull(),
    );

    const input = document.querySelector("#prompt-input");
    await fireEvent.input(input, { target: { value: "hello" } });
    await fireEvent.click(document.querySelector("#send-btn"));

    await waitFor(() => expect(view.scrollTop).toBe(3000));
    await waitFor(() =>
      expect(document.querySelector(".new-messages-btn")).toBeNull(),
    );
    await waitFor(() =>
      expect(document.querySelector(".msg-user")).not.toBeNull(),
    );
  });
});
