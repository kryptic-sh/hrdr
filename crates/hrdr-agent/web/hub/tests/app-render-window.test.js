import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { tick } from "svelte";
import { beforeEach, describe, expect, it, vi } from "vitest";
import App from "../src/App.svelte";
import {
  MAX_RETAINED_ITEMS,
  WINDOW_ESTIMATE_HEIGHT,
  WINDOW_FALLBACK_VIEWPORT,
  captureAnchor,
  computeWindow,
} from "../src/lib/window.js";
import {
  markdownStats,
  resetMarkdownState,
  resetMarkdownStats,
} from "../src/lib/markdown.js";
import {
  authResponse,
  capturePollTimer,
  installFetch,
  jsonResponse,
  makeSession,
  sseFrame,
} from "./helpers.js";

function controllableSse() {
  const encoder = new TextEncoder();
  let controller = null;
  const body = new ReadableStream({
    start(nextController) {
      controller = nextController;
    },
  });
  return {
    response: {
      ok: true,
      status: 200,
      headers: { "content-type": "text/event-stream" },
      body,
    },
    push(text) {
      controller.enqueue(encoder.encode(text));
    },
    close() {
      controller.close();
    },
  };
}

function installSingleStream(streamResponse) {
  let streamCalls = 0;
  let promptBodies = [];
  installFetch((path, init) => {
    if (path === "/api/auth") return authResponse("bearer");
    if (path === "/api/sessions") return jsonResponse([makeSession()]);
    if (path === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      return streamCalls === 1 ? streamResponse : controllableSse().response;
    }
    if (path === "/api/sessions/hs_a/prompt") {
      promptBodies.push(JSON.parse(init.body));
      return jsonResponse({ ok: true });
    }
    throw new Error("unexpected fetch " + path);
  });
  return {
    getStreamCalls: () => streamCalls,
    promptBodies,
  };
}

function frameBody(frames) {
  return frames.join("");
}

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
}

function mountedCount() {
  return document.querySelectorAll(".transcript-item").length;
}

function spacerHeightPx(selector) {
  const element = document.querySelector(selector);
  expect(element).not.toBeNull();
  return Number.parseInt(element.style.height, 10) || 0;
}

function retainedCountFromDom() {
  return (
    spacerHeightPx(".transcript-spacer-top") / WINDOW_ESTIMATE_HEIGHT +
    mountedCount() +
    spacerHeightPx(".transcript-spacer-bottom") / WINDOW_ESTIMATE_HEIGHT
  );
}

describe("hub PWA markdown, streaming performance and windowing", () => {
  beforeEach(() => {
    resetMarkdownState();
  });

  it("renders markdown in streamed entries and keeps tool, ask and usage output plain", async () => {
    capturePollTimer();
    const frames = [
      sseFrame(1, "turn_start"),
      sseFrame(2, "reasoning_delta", { text: "**Thinking** ~~old~~" }),
      sseFrame(3, "text_delta", {
        text: [
          "## Answer",
          "",
          "**bold** _em_ `inline` [ext](https://example.com)",
          "",
          "- one",
          "- two",
          "",
          "```js",
          "let x = 1;",
          "```",
          "",
          "| A | B |",
          "| - | - |",
          "| 1 | 2 |",
          "",
          "> quoted",
        ].join("\n"),
      }),
      sseFrame(4, "tool_start", { id: "t1", name: "read", args: "**args** <img src=x>" }),
      sseFrame(5, "tool_output", { id: "t1", chunk: "# raw output\nline two" }),
      sseFrame(6, "tool_end", {
        id: "t1",
        name: "read",
        ok: true,
        result: "<b>result</b>",
      }),
      sseFrame(7, "notice", { message: "> quoted notice" }),
      sseFrame(8, "ask_prompt", {
        request_id: "req1",
        question: "Pick **one**",
        options: ["**A**"],
      }),
      sseFrame(9, "usage", { prompt_tokens: 1, completion_tokens: 2 }),
      sseFrame(10, "turn_end", { error: "**boom**" }),
    ];
    installSingleStream(
      controllableSseResponseFromFrames(frames),
    );

    render(App);
    await waitFor(() =>
      expect(document.querySelector(".msg-assistant h2")).toHaveTextContent("Answer"),
    );

    const assistant = document.querySelector(".msg-assistant");
    expect(assistant.querySelector("strong")).toHaveTextContent("bold");
    expect(assistant.querySelector("em")).toHaveTextContent("em");
    expect(assistant.querySelectorAll("ul li")).toHaveLength(2);
    expect(assistant.querySelector("blockquote")).toHaveTextContent("quoted");
    expect(assistant.querySelector("pre code")).toHaveClass("language-js");
    expect(assistant.querySelector("table thead th")).toHaveTextContent("A");
    const link = assistant.querySelector("a");
    expect(link).toHaveAttribute("href", "https://example.com");
    expect(link).toHaveAttribute("target", "_blank");
    expect(link).toHaveAttribute("rel", "noopener noreferrer");

    // Both activity sections arrive collapsed: the reader lists them.
    await waitFor(() =>
      expect(document.querySelectorAll(".activity-summary")).toHaveLength(2),
    );
    for (const summary of document.querySelectorAll(".activity-summary")) {
      await fireEvent.click(summary);
    }

    await waitFor(() =>
      expect(document.querySelector(".reasoning-body strong")).toHaveTextContent("Thinking"),
    );
    expect(document.querySelector(".reasoning-body del")).toHaveTextContent("old");
    expect(document.querySelector(".notice-card blockquote")).toHaveTextContent("quoted notice");
    expect(document.querySelector(".error-card strong")).toHaveTextContent("boom");

    const tool = document.querySelector(".tool-card");
    const preTexts = Array.from(tool.querySelectorAll(".tool-pre")).map(
      (pre) => pre.textContent,
    );
    // The core's tool entry holds one result: the call's end replaced the
    // chunks it streamed. Args that are not a JSON object fall back to the
    // generic card, whose one clipped arg line stays escaped text.
    expect(preTexts).toEqual(["<b>result</b>"]);
    expect(tool.querySelector(".generic-value")).toHaveTextContent(
      "**args** <img src=x>",
    );
    expect(tool.querySelector("strong")).toBeNull();
    expect(tool.querySelector("img")).toBeNull();
    expect(tool.querySelector("h1")).toBeNull();
    expect(tool.querySelector(".tool-badge")).toHaveTextContent("ok");

    expect(document.querySelector(".interactive-question")).toHaveTextContent("Pick **one**");
    expect(document.querySelector(".interactive-question strong")).toBeNull();
    expect(screen.getByRole("button", { name: "1. **A**" })).toBeInTheDocument();
    // The usage readout is one status strip under the composer, not a
    // transcript item, and it is plain text.
    expect(document.querySelector("#usage-status")).toHaveTextContent("in: 1 · out: 2");
    expect(document.querySelector("#usage-status strong")).toBeNull();
    expect(document.querySelector("#transcript #usage-status")).toBeNull();

    const promptInput = document.querySelector("#prompt-input");
    await fireEvent.input(promptInput, { target: { value: "**user request**" } });
    await fireEvent.submit(document.querySelector("#composer-form"));
    await waitFor(() =>
      expect(document.querySelector(".msg-user strong")).toHaveTextContent("user request"),
    );
  });

  it("collapses rapid streaming deltas into one final parse when the entry closes", async () => {
    capturePollTimer();
    const frames = [sseFrame(1, "turn_start")];
    for (let index = 0; index < 40; index += 1) {
      const delta = `**delta ${index}** `;
      frames.push(sseFrame(index + 2, "text_delta", { text: delta }));
    }
    frames.push(sseFrame(42, "turn_end"));
    installSingleStream(controllableSseResponseFromFrames(frames));

    render(App);
    await waitFor(() =>
      expect(document.querySelectorAll(".msg-assistant strong")).toHaveLength(40),
    );
    expect(markdownStats().parses).toBe(1);
    const assistant = document.querySelector(".msg-assistant");
    expect(assistant).toHaveTextContent("delta 0");
    expect(assistant).toHaveTextContent("delta 39");
    expect(assistant.querySelectorAll("strong")).toHaveLength(40);
  });

  it("only reparses the active streaming entry and leaves closed entries untouched", async () => {
    capturePollTimer();
    const stream = controllableSse();
    const { getStreamCalls } = installSingleStream(stream.response);
    render(App);
    await waitFor(() => expect(getStreamCalls()).toBe(1));

    const notices = [];
    for (let index = 0; index < 5; index += 1) {
      notices.push(sseFrame(index + 1, "notice", { message: `closed **${index}**` }));
    }
    stream.push(frameBody(notices));
    await waitFor(() =>
      expect(document.querySelectorAll(".notice-card strong")).toHaveLength(5),
    );
    const firstNotice = document.querySelector(".notice-card");
    expect(firstNotice).toHaveTextContent("closed 0");
    resetMarkdownStats();

    const deltas = [];
    for (let index = 0; index < 12; index += 1) {
      deltas.push(sseFrame(6 + index, "text_delta", { text: `**active ${index}** ` }));
    }
    deltas.push(sseFrame(18, "turn_end"));
    stream.push(frameBody(deltas));
    await waitFor(() =>
      expect(document.querySelectorAll(".msg-assistant strong")).toHaveLength(12),
    );

    expect(markdownStats().parses).toBe(1);
    expect(document.querySelector(".notice-card")).toBe(firstNotice);
    expect(document.contains(firstNotice)).toBe(true);
    expect(document.querySelectorAll(".notice-card strong")).toHaveLength(5);
    stream.close();
  });

  it("mounts a bounded window for hundreds of entries, shifts on scroll and caches remounts", async () => {
    capturePollTimer();
    const total = 300;
    const frames = [];
    for (let index = 0; index < total; index += 1) {
      frames.push(sseFrame(index + 1, "notice", { message: `notice ${index}` }));
    }
    installSingleStream(controllableSseResponseFromFrames(frames));

    render(App);
    await waitFor(() =>
      expect(document.querySelector(".transcript-item")).toHaveTextContent("notice 0"),
    );

    const initialWindow = computeWindow(total, 0, WINDOW_FALLBACK_VIEWPORT);
    expect(mountedCount()).toBe(initialWindow.end - initialWindow.start);
    expect(mountedCount()).toBeLessThan(total);
    expect(spacerHeightPx(".transcript-spacer-top")).toBe(0);
    expect(spacerHeightPx(".transcript-spacer-bottom")).toBe(
      (total - initialWindow.end) * WINDOW_ESTIMATE_HEIGHT,
    );

    const transcript = document.querySelector("#transcript");
    defineTranscriptGeometry(transcript, {
      clientHeight: 400,
      scrollHeight: total * WINDOW_ESTIMATE_HEIGHT,
      scrollTop: 100 * WINDOW_ESTIMATE_HEIGHT,
    });
    scrollTranscriptUser(transcript, 100 * WINDOW_ESTIMATE_HEIGHT);
    await tick();

    const scrolledWindow = computeWindow(
      total,
      100 * WINDOW_ESTIMATE_HEIGHT,
      400,
    );
    await waitFor(() =>
      expect(document.querySelector(".transcript-item")).toHaveAttribute(
        "data-item-id",
        `item-${scrolledWindow.start + 1}`,
      ),
    );
    expect(mountedCount()).toBe(scrolledWindow.end - scrolledWindow.start);
    expect(spacerHeightPx(".transcript-spacer-top")).toBe(
      scrolledWindow.start * WINDOW_ESTIMATE_HEIGHT,
    );
    expect(spacerHeightPx(".transcript-spacer-bottom")).toBe(
      (total - scrolledWindow.end) * WINDOW_ESTIMATE_HEIGHT,
    );

    scrollTranscriptUser(transcript, total * WINDOW_ESTIMATE_HEIGHT);
    await waitFor(() => {
      const items = document.querySelectorAll(".transcript-item");
      const last = items[items.length - 1];
      expect(last).toHaveAttribute("data-item-id", "item-300");
      expect(last).toHaveTextContent("notice 299");
    });
    expect(spacerHeightPx(".transcript-spacer-bottom")).toBe(0);

    const beforeReturn = markdownStats();
    scrollTranscriptUser(transcript, 0);
    await waitFor(() =>
      expect(document.querySelector(".transcript-item")).toHaveTextContent("notice 0"),
    );
    const afterReturn = markdownStats();
    expect(afterReturn.parses).toBe(beforeReturn.parses);
    expect(afterReturn.cacheHits).toBeGreaterThan(beforeReturn.cacheHits);
  });

  it("trims retained entries beyond the cap and anchors scroll when not near the bottom", async () => {
    capturePollTimer();
    const stream = controllableSse();
    const { getStreamCalls } = installSingleStream(stream.response);
    render(App);
    await waitFor(() => expect(getStreamCalls()).toBe(1));

    const initialFrames = [];
    for (let index = 0; index < MAX_RETAINED_ITEMS; index += 1) {
      initialFrames.push(sseFrame(index + 1, "notice", { message: `notice ${index}` }));
    }
    stream.push(frameBody(initialFrames));
    await waitFor(() =>
      expect(document.querySelector(".transcript-item")).toHaveTextContent("notice 0"),
    );
    expect(retainedCountFromDom()).toBe(MAX_RETAINED_ITEMS);
    expect(mountedCount()).toBeLessThan(MAX_RETAINED_ITEMS);

    const transcript = document.querySelector("#transcript");
    defineTranscriptGeometry(transcript, {
      clientHeight: 400,
      scrollHeight: 100_000,
      scrollTop: 50_000,
    });
    scrollTranscriptUser(transcript, 50_000);
    await tick();

    stream.push(
      frameBody([sseFrame(MAX_RETAINED_ITEMS + 1, "notice", { message: "notice latest" })]),
    );
    await waitFor(() =>
      expect(transcript.scrollTop).toBe(50_000 - WINDOW_ESTIMATE_HEIGHT),
    );
    expect(retainedCountFromDom()).toBe(MAX_RETAINED_ITEMS);

    scrollTranscriptUser(transcript, MAX_RETAINED_ITEMS * WINDOW_ESTIMATE_HEIGHT);
    await waitFor(() =>
      expect(document.querySelector("#transcript")).toHaveTextContent("notice latest"),
    );
    expect(document.querySelector("#transcript")).not.toHaveTextContent("notice 0 ");
    expect(screen.queryByText("notice 0")).not.toBeInTheDocument();
    stream.close();
  });

  it("keeps a tall visible first item mounted using measured heights", async () => {
    capturePollTimer();
    mockItemRects({ "item-1": 800 });
    const total = 30;
    const frames = [];
    for (let index = 0; index < total; index += 1) {
      frames.push(sseFrame(index + 1, "notice", { message: `tall ${index}` }));
    }
    installSingleStream(controllableSseResponseFromFrames(frames));

    render(App);
    await waitFor(() =>
      expect(document.querySelector('.transcript-item[data-item-id="item-1"]')).not.toBeNull(),
    );
    const transcript = document.querySelector("#transcript");
    defineTranscriptGeometry(transcript, {
      clientHeight: 400,
      scrollHeight: 800 + (total - 1) * WINDOW_ESTIMATE_HEIGHT,
      scrollTop: 648,
    });
    scrollTranscriptUser(transcript, 648);
    await tick();

    await waitFor(() =>
      expect(document.querySelector(".transcript-item")).toHaveAttribute(
        "data-item-id",
        "item-1",
      ),
    );
    expect(document.querySelector('.transcript-item[data-item-id="item-1"]')).not.toBeNull();
    expect(spacerHeightPx(".transcript-spacer-top")).toBe(0);
    await waitFor(() =>
      expect(spacerHeightPx(".transcript-spacer-bottom")).toBe(
        800 +
          (total - 1) * WINDOW_ESTIMATE_HEIGHT -
          (800 + 12 * WINDOW_ESTIMATE_HEIGHT),
      ),
    );
  });

  it("anchors scroll on trim by the measured height of removed entries", async () => {
    capturePollTimer();
    mockItemRects({ "item-1": 500, "item-2": 300 });
    const stream = controllableSse();
    const { getStreamCalls } = installSingleStream(stream.response);
    render(App);
    await waitFor(() => expect(getStreamCalls()).toBe(1));

    const frames = [];
    for (let index = 0; index < MAX_RETAINED_ITEMS; index += 1) {
      frames.push(sseFrame(index + 1, "notice", { message: `measured ${index}` }));
    }
    stream.push(frameBody(frames));
    await waitFor(() =>
      expect(document.querySelector('.transcript-item[data-item-id="item-1"]')).not.toBeNull(),
    );
    const expectedTotal = 500 + 300 + (MAX_RETAINED_ITEMS - 2) * WINDOW_ESTIMATE_HEIGHT;
    const expectedBottom =
      expectedTotal - (500 + 300 + 8 * WINDOW_ESTIMATE_HEIGHT);
    await waitFor(() =>
      expect(spacerHeightPx(".transcript-spacer-bottom")).toBe(expectedBottom),
    );

    const transcript = document.querySelector("#transcript");
    defineTranscriptGeometry(transcript, {
      clientHeight: 400,
      scrollHeight: 100_000,
      scrollTop: 50_000,
    });
    scrollTranscriptUser(transcript, 50_000);
    await tick();

    stream.push(
      frameBody([sseFrame(MAX_RETAINED_ITEMS + 1, "notice", { message: "latest" })]),
    );
    await waitFor(() => expect(transcript.scrollTop).toBe(50_000 - 500));
    stream.close();
  });

  it("keeps stick-to-bottom following debounced growth but not when scrolled up", async () => {
    capturePollTimer();
    mockItemRects({});
    const resizeObserver = installMockResizeObserver();
    const stream = controllableSse();
    const { getStreamCalls } = installSingleStream(stream.response);
    render(App);
    await waitFor(() => expect(getStreamCalls()).toBe(1));

    let scrollHeight = 800;
    let scrollTopValue = 400;
    const transcript = document.querySelector("#transcript");
    Object.defineProperty(transcript, "clientHeight", {
      configurable: true,
      value: 400,
    });
    Object.defineProperty(transcript, "scrollHeight", {
      configurable: true,
      get: () => scrollHeight,
    });
    Object.defineProperty(transcript, "scrollTop", {
      configurable: true,
      get: () => scrollTopValue,
      set: (value) => {
        scrollTopValue = value;
      },
    });
    scrollTranscriptUser(transcript, 400);

    stream.push(
      frameBody([
        sseFrame(1, "turn_start"),
        sseFrame(2, "text_delta", {
          text: Array.from({ length: 5 }, (_, index) => `**grow ${index}**`).join("\n\n"),
        }),
      ]),
    );
    await waitFor(() =>
      expect(document.querySelectorAll(".msg-assistant strong")).toHaveLength(5),
    );
    const row = document.querySelector('.transcript-item[data-item-id="item-2"]');
    expect(row).not.toBeNull();
    scrollHeight += 400 - WINDOW_ESTIMATE_HEIGHT;
    expect(resizeObserver.triggerFor(row, 400)).toBe(true);
    await tick();
    await waitFor(() => expect(scrollTopValue).toBe(scrollHeight));

    scrollTranscriptUser(transcript, 100);
    const heightBeforeScrollUp = scrollTopValue;
    scrollHeight += 300;
    expect(resizeObserver.triggerFor(row, 700)).toBe(true);
    await tick();
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(scrollTopValue).toBe(heightBeforeScrollUp);
    expect(scrollTopValue).not.toBe(scrollHeight);
    stream.close();
  });

  it("invalidates and remeasures heights when the transcript width changes", async () => {
    capturePollTimer();
    let currentWidth = 800;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(
      function getBoundingClientRect() {
        const itemId = this.dataset && this.dataset.itemId;
        let height = 0;
        if (itemId === "item-3") {
          height = currentWidth <= 600 ? 350 : 200;
        } else if (itemId) {
          height = WINDOW_ESTIMATE_HEIGHT;
        }
        return {
          x: 0,
          y: 0,
          top: 0,
          left: 0,
          right: currentWidth,
          bottom: height,
          width: currentWidth,
          height,
          toJSON() {
            return this;
          },
        };
      },
    );
    const total = 40;
    const frames = [];
    for (let index = 0; index < total; index += 1) {
      frames.push(sseFrame(index + 1, "notice", { message: `resize ${index}` }));
    }
    installSingleStream(controllableSseResponseFromFrames(frames));

    render(App);
    await waitFor(() =>
      expect(document.querySelector('.transcript-item[data-item-id="item-3"]')).not.toBeNull(),
    );
    const transcript = document.querySelector("#transcript");
    let scrollTopValue = 0;
    Object.defineProperty(transcript, "clientWidth", {
      configurable: true,
      get: () => currentWidth,
    });
    Object.defineProperty(transcript, "clientHeight", {
      configurable: true,
      value: 400,
    });
    Object.defineProperty(transcript, "scrollHeight", {
      configurable: true,
      value: 10_000,
    });
    Object.defineProperty(transcript, "scrollTop", {
      configurable: true,
      get: () => scrollTopValue,
      set: (value) => {
        scrollTopValue = value;
      },
    });
    scrollTranscriptUser(transcript, 1500);
    await tick();
    const topAt800 =
      WINDOW_ESTIMATE_HEIGHT * 11 + (200 - WINDOW_ESTIMATE_HEIGHT);
    await waitFor(() => expect(spacerHeightPx(".transcript-spacer-top")).toBe(topAt800));

    currentWidth = 500;
    window.dispatchEvent(new Event("resize"));
    await tick();
    await waitFor(() =>
      expect(spacerHeightPx(".transcript-spacer-top")).toBe(
        11 * WINDOW_ESTIMATE_HEIGHT,
      ),
    );
    expect(transcript.scrollTop).toBe(19 * WINDOW_ESTIMATE_HEIGHT - -4);
    expect(document.querySelector('.transcript-item[data-item-id="item-20"]')).not.toBeNull();

    scrollTranscriptUser(transcript, 0);
    await waitFor(() =>
      expect(document.querySelector('.transcript-item[data-item-id="item-3"]')).not.toBeNull(),
    );
    await tick();
    scrollTranscriptUser(transcript, 1500);
    await waitFor(() =>
      expect(spacerHeightPx(".transcript-spacer-top")).toBe(
        8 * WINDOW_ESTIMATE_HEIGHT + (350 - WINDOW_ESTIMATE_HEIGHT),
      ),
    );
  });

  it.each([
    ["tool_output", { id: "tx", chunk: "tool output" }],
    ["tool_end", { id: "ty", name: "read", ok: true, result: "done" }],
  ])(
    "ignores %s for a tool call the transcript never opened",
    async (kind, fields) => {
      capturePollTimer();
      const stream = controllableSse();
      const { getStreamCalls } = installSingleStream(stream.response);
      render(App);
      await waitFor(() => expect(getStreamCalls()).toBe(1));

      stream.push(
        frameBody([
          sseFrame(1, "text_delta", { text: "**streamed**" }),
          sseFrame(2, kind, fields),
        ]),
      );
      for (let index = 0; index < 40; index += 1) {
        await Promise.resolve();
      }
      await tick();
      await Promise.resolve();
      await tick();
      expect(document.querySelector(".msg-assistant strong")).toHaveTextContent("streamed");
      expect(markdownStats().parses).toBe(1);
      // The core ignores output or an end for a call it never saw, so the
      // page grows no card for it.
      expect(document.querySelector(".tool-card")).toBeNull();
      expect(document.querySelectorAll(".transcript-item")).toHaveLength(1);
      stream.close();
    },
  );

  it("unpins on incremental wheel scroll-up from the bottom and stays unpinned", async () => {
    const { stream, transcript, maxTop } = await setupGestureTranscript();
    const steps = [
      maxTop - 4,
      maxTop - 20,
      maxTop - 70,
      maxTop - 140,
      maxTop - 600,
    ];
    for (const target of steps) {
      dispatchWheel(transcript, -1);
      transcript.scrollTop = target;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(target);
    }
    stream.push(
      frameBody([sseFrame(41, "notice", { message: "growth while scrolled up" })]),
    );
    await tick();
    await tick();
    expect(transcript.scrollTop).toBe(steps[steps.length - 1]);
    stream.close();
  });

  it("unpins during scrollbar pointer drag across incremental scroll events", async () => {
    const { stream, transcript, maxTop } = await setupGestureTranscript();
    transcript.dispatchEvent(new Event("pointerdown", { bubbles: true }));
    const steps = [maxTop - 12, maxTop - 40, maxTop - 120, maxTop - 350];
    for (const target of steps) {
      transcript.scrollTop = target;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(target);
    }
    stream.push(
      frameBody([sseFrame(41, "notice", { message: "growth during drag" })]),
    );
    await tick();
    await tick();
    expect(transcript.scrollTop).toBe(steps[steps.length - 1]);
    transcript.dispatchEvent(new Event("pointerup", { bubbles: true }));
    await tick();
    expect(transcript.scrollTop).toBe(steps[steps.length - 1]);
    stream.close();
  });

  it("unpins during touchmove scrolling and keeps intent across small steps", async () => {
    const { stream, transcript, maxTop } = await setupGestureTranscript();
    transcript.dispatchEvent(new Event("touchstart", { bubbles: true }));
    const steps = [maxTop - 8, maxTop - 30, maxTop - 75, maxTop - 200];
    for (const target of steps) {
      transcript.dispatchEvent(new Event("touchmove", { bubbles: true }));
      transcript.scrollTop = target;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(target);
    }
    transcript.dispatchEvent(new Event("touchend", { bubbles: true }));
    await tick();
    expect(transcript.scrollTop).toBe(steps[steps.length - 1]);
    stream.close();
  });

  it("unpins on keyboard scroll keys while held", async () => {
    const { stream, transcript, maxTop } = await setupGestureTranscript();
    const steps = [maxTop - 20, maxTop - 50, maxTop - 110, maxTop - 400];
    for (const target of steps) {
      transcript.dispatchEvent(
        new KeyboardEvent("keydown", { key: "PageUp", repeat: true, bubbles: true }),
      );
      transcript.scrollTop = target;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(target);
    }
    transcript.dispatchEvent(new KeyboardEvent("keyup", { key: "PageUp", bubbles: true }));
    await tick();
    expect(transcript.scrollTop).toBe(steps[steps.length - 1]);
    stream.close();
  });

  it("does not unpin on layout-driven scroll clamps but unpins on user wheel-up", async () => {
    const env = await setupGestureTranscript();
    const { stream, transcript } = env;
    env.setScrollHeight(2900);
    transcript.scrollTop = 2500;
    transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
    await tick();
    env.setScrollHeight(3000);
    stream.push(
      frameBody([sseFrame(41, "notice", { message: "growth after clamp" })]),
    );
    await waitFor(() => expect(transcript.scrollTop).toBe(2600));

    dispatchWheel(transcript, -1);
    transcript.scrollTop = 2585;
    transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
    await tick();
    expect(transcript.scrollTop).toBe(2585);
    stream.close();
  });

  it.each([
    [
      "touch",
      (transcript) => {
        transcript.dispatchEvent(new Event("touchstart", { bubbles: true }));
        transcript.dispatchEvent(new Event("touchmove", { bubbles: true }));
      },
    ],
    [
      "pointer",
      (transcript) => {
        transcript.dispatchEvent(new Event("pointerdown", { bubbles: true }));
      },
    ],
    [
      "wheel",
      (transcript) => {
        dispatchWheel(transcript, -20);
      },
    ],
  ])(
    "does not unpin on a layout clamp during an active %s gesture",
    async (_kind, startGesture) => {
      const env = await setupGestureTranscript();
      const { stream, transcript } = env;
      startGesture(transcript);
      env.setScrollHeight(2900);
      transcript.scrollTop = 2500;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      env.setScrollHeight(3200);
      stream.push(
        frameBody([sseFrame(41, "notice", { message: "after clamp" })]),
      );
      await waitFor(() => expect(transcript.scrollTop).toBe(2800));
      stream.close();
    },
  );

  it("does not re-pin an active upward gesture on clamp or growth", async () => {
    const env = await setupGestureTranscript();
    const { stream, transcript } = env;
    dispatchWheel(transcript, -20);
    transcript.scrollTop = 2580;
    transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
    await tick();
    expect(transcript.scrollTop).toBe(2580);

    env.setScrollHeight(2900);
    transcript.scrollTop = 2500;
    transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
    await tick();
    env.setScrollHeight(3200);
    stream.push(
      frameBody([sseFrame(41, "notice", { message: "growth while dragging up" })]),
    );
    await tick();
    await tick();
    expect(transcript.scrollTop).toBe(2500);
    stream.close();
  });

  it("unpins on upward non-gesture scrollbar scroll events without pointer events", async () => {
    const { stream, transcript, maxTop } = await setupGestureTranscript();
    const steps = [maxTop - 8, maxTop - 30, maxTop - 120, maxTop - 300];
    for (const target of steps) {
      transcript.scrollTop = target;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(target);
    }
    stream.push(
      frameBody([sseFrame(41, "notice", { message: "growth after scrollbar drag" })]),
    );
    await tick();
    await tick();
    expect(transcript.scrollTop).toBe(steps[steps.length - 1]);
    stream.close();
  });

  it.each(["pointerup", "pointercancel"])(
    "ends pointer gestures when %s fires on window",
    async (releaseType) => {
      const env = await setupGestureTranscript();
      const { stream, transcript } = env;
      transcript.dispatchEvent(new Event("pointerdown", { bubbles: true }));
      transcript.scrollTop = env.maxTop - 20;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(env.maxTop - 20);

      window.dispatchEvent(new Event(releaseType));
      await new Promise((resolve) => setTimeout(resolve, 220));

      transcript.scrollTop = env.maxTop;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      env.setScrollHeight(3200);
      stream.push(
        frameBody([sseFrame(41, "notice", { message: "after pointer release" })]),
      );
      await waitFor(() => expect(transcript.scrollTop).toBe(2800));
      stream.close();
    },
  );

  it("does not misclassify trim anchor writes during an active pointer gesture", async () => {
    const env = await setupGestureTranscript(MAX_RETAINED_ITEMS, 50_200);
    const { stream, transcript } = env;
    transcript.scrollTop = 49_000;
    transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
    await tick();
    expect(transcript.scrollTop).toBe(49_000);

    transcript.dispatchEvent(new Event("pointerdown", { bubbles: true }));
    stream.push(
      frameBody([
        sseFrame(MAX_RETAINED_ITEMS + 1, "notice", { message: "trim during drag" }),
      ]),
    );
    await waitFor(() =>
      expect(transcript.scrollTop).toBe(49_000 - WINDOW_ESTIMATE_HEIGHT),
    );
    transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
    await tick();

    transcript.scrollTop = 49_760;
    transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
    await waitFor(() => expect(transcript.scrollTop).toBe(49_800));
    stream.close();
  });

  it("does not misclassify anchor restoration writes during an active pointer gesture", async () => {
    capturePollTimer();
    let currentWidth = 500;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(
      function getBoundingClientRect() {
        const itemId = this.dataset && this.dataset.itemId;
        let height = 0;
        if (itemId === "item-3") {
          height = currentWidth <= 600 ? 350 : 200;
        } else if (itemId) {
          height = WINDOW_ESTIMATE_HEIGHT;
        }
        return {
          x: 0,
          y: 0,
          top: 0,
          left: 0,
          right: currentWidth,
          bottom: height,
          width: currentWidth,
          height,
          toJSON() {
            return this;
          },
        };
      },
    );
    const total = 40;
    const frames = [];
    for (let index = 0; index < total; index += 1) {
      frames.push(sseFrame(index + 1, "notice", { message: `anchor ${index}` }));
    }
    installSingleStream(controllableSseResponseFromFrames(frames));
    render(App);
    await waitFor(() =>
      expect(document.querySelector('.transcript-item[data-item-id="item-3"]')).not.toBeNull(),
    );
    const transcript = document.querySelector("#transcript");
    let scrollTopValue = 0;
    const maxTop = 9_600;
    Object.defineProperty(transcript, "clientWidth", {
      configurable: true,
      get: () => currentWidth,
    });
    Object.defineProperty(transcript, "clientHeight", {
      configurable: true,
      value: 400,
    });
    Object.defineProperty(transcript, "scrollHeight", {
      configurable: true,
      value: 10_000,
    });
    Object.defineProperty(transcript, "scrollTop", {
      configurable: true,
      get: () => scrollTopValue,
      set: (value) => {
        scrollTopValue = Math.max(0, Math.min(Number(value) || 0, maxTop));
      },
    });
    transcript.scrollTop = maxTop;
    transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
    await tick();
    transcript.scrollTop = 8_000;
    transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
    await tick();

    transcript.dispatchEvent(new Event("pointerdown", { bubbles: true }));
    currentWidth = 800;
    window.dispatchEvent(new Event("resize"));
    await tick();
    await waitFor(() =>
      expect(transcript.scrollTop).toBeLessThan(8_000),
    );
    transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
    await tick();

    transcript.scrollTop = 9_550;
    transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
    await waitFor(() => expect(transcript.scrollTop).toBe(maxTop));
  });

  it.each(["touch", "pointer"])(
    "re-pins when an active %s gesture reverses back to the bottom",
    async (kind) => {
      const env = await setupGestureTranscript();
      const { stream, transcript } = env;
      if (kind === "touch") {
        transcript.dispatchEvent(new Event("touchstart", { bubbles: true }));
        transcript.dispatchEvent(new Event("touchmove", { bubbles: true }));
      } else {
        transcript.dispatchEvent(pointerEvent("pointerdown", 1));
      }
      transcript.scrollTop = env.maxTop - 20;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(env.maxTop - 20);

      transcript.scrollTop = env.maxTop;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      env.setScrollHeight(3200);
      stream.push(
        frameBody([sseFrame(41, "notice", { message: "after reversal" })]),
      );
      await waitFor(() => expect(transcript.scrollTop).toBe(2800));
      stream.close();
    },
  );

  it("keeps an active gesture until every tracked pointer releases and ignores extra pointers", async () => {
    const env = await setupGestureTranscript();
    const { stream, transcript } = env;
    vi.useFakeTimers();
    try {
      transcript.dispatchEvent(pointerEvent("pointerdown", 1));
      transcript.scrollTop = env.maxTop - 20;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(env.maxTop - 20);

      transcript.dispatchEvent(pointerEvent("pointerdown", 2));
      window.dispatchEvent(pointerEvent("pointerup", 2, false));
      await vi.advanceTimersByTimeAsync(200);
      await flushApp();
      expect(transcript.scrollTop).toBe(env.maxTop - 20);

      env.setScrollHeight(2900);
      transcript.scrollTop = 2500;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      env.setScrollHeight(3200);
      stream.push(
        frameBody([sseFrame(41, "notice", { message: "growth after second pointer" })]),
      );
      await flushApp();
      expect(transcript.scrollTop).toBe(2500);
    } finally {
      vi.useRealTimers();
      stream.close();
    }
  });

  it("starts a fresh pointer gesture with direction and reversal after safety timeout expiry", async () => {
    const env = await setupGestureTranscript();
    const { stream, transcript } = env;
    vi.useFakeTimers();
    try {
      transcript.dispatchEvent(pointerEvent("pointerdown", 1));
      await vi.advanceTimersByTimeAsync(1100);

      transcript.dispatchEvent(pointerEvent("pointerdown", 2));
      transcript.scrollTop = env.maxTop - 20;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(env.maxTop - 20);

      env.setScrollHeight(2900);
      transcript.scrollTop = 2500;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      env.setScrollHeight(3200);
      stream.push(
        frameBody([sseFrame(41, "notice", { message: "clamp after timeout" })]),
      );
      await flushApp();
      expect(transcript.scrollTop).toBe(2500);

      transcript.scrollTop = 2800;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      env.setScrollHeight(3600);
      stream.push(
        frameBody([sseFrame(42, "notice", { message: "reversal after timeout" })]),
      );
      await flushApp();
      expect(transcript.scrollTop).toBe(3200);
    } finally {
      vi.useRealTimers();
      stream.close();
    }
  });

  it("recovers cleanly when the safety timeout expires while a pointer is still down", async () => {
    const env = await setupGestureTranscript();
    const { stream, transcript } = env;
    vi.useFakeTimers();
    try {
      transcript.dispatchEvent(pointerEvent("pointerdown", 1));
      await vi.advanceTimersByTimeAsync(1100);
      transcript.dispatchEvent(pointerEvent("pointerdown", 1));

      transcript.scrollTop = env.maxTop - 20;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      env.setScrollHeight(2900);
      transcript.scrollTop = 2500;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      env.setScrollHeight(3200);
      stream.push(
        frameBody([sseFrame(41, "notice", { message: "after stale pointer recovery" })]),
      );
      await flushApp();
      expect(transcript.scrollTop).toBe(2500);
    } finally {
      vi.useRealTimers();
      stream.close();
    }
  });

  it.each(["wheel", "touch"])(
    "keeps an active pointer drag across a %s timeout",
    async (kind) => {
      const env = await setupGestureTranscript();
      const { stream, transcript } = env;
      vi.useFakeTimers();
      try {
        transcript.dispatchEvent(pointerEvent("pointerdown", 1));
        if (kind === "wheel") {
          dispatchWheel(transcript, -20);
        } else {
          transcript.dispatchEvent(new Event("touchstart", { bubbles: true }));
          transcript.dispatchEvent(new Event("touchmove", { bubbles: true }));
        }
        await vi.advanceTimersByTimeAsync(250);

        transcript.scrollTop = env.maxTop - 20;
        transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
        await tick();
        env.setScrollHeight(2900);
        transcript.scrollTop = 2500;
        transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
        await tick();
        env.setScrollHeight(3200);
        stream.push(
          frameBody([sseFrame(41, "notice", { message: `after ${kind} timeout` })]),
        );
        await flushApp();
        expect(transcript.scrollTop).toBe(2500);
      } finally {
        vi.useRealTimers();
        stream.close();
      }
    },
  );

  it("refreshes the pointer safety timeout on pointermove during a long drag", async () => {
    const env = await setupGestureTranscript();
    const { stream, transcript } = env;
    vi.useFakeTimers();
    try {
      transcript.dispatchEvent(pointerEvent("pointerdown", 1));
      await vi.advanceTimersByTimeAsync(900);
      window.dispatchEvent(pointerEvent("pointermove", 1, false));
      await vi.advanceTimersByTimeAsync(900);
      transcript.scrollTop = env.maxTop - 20;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(env.maxTop - 20);

      env.setScrollHeight(2900);
      transcript.scrollTop = 2500;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      env.setScrollHeight(3200);
      stream.push(
        frameBody([sseFrame(41, "notice", { message: "long drag" })]),
      );
      for (let index = 0; index < 20; index += 1) {
        await Promise.resolve();
      }
      await tick();
      await tick();
      expect(transcript.scrollTop).toBe(2500);
    } finally {
      vi.useRealTimers();
      stream.close();
    }
  });

  it("keeps anchor restoration across delayed debounced measurements and clears it after 300ms", async () => {
    const env = await setupAnchorLifecycleTranscript();
    const { transcript, resizeObserver, setWidth } = env;
    vi.useFakeTimers();
    try {
      setWidth(500);
      window.dispatchEvent(new Event("resize"));
      await tick();
      expect(transcript.scrollTop).toBe(1500);

      await vi.advanceTimersByTimeAsync(200);
      const row15 = document.querySelector('.transcript-item[data-item-id="item-15"]');
      expect(row15).not.toBeNull();
      expect(resizeObserver.triggerFor(row15, 150)).toBe(true);
      await tick();
      expect(transcript.scrollTop).toBe(1578);

      await vi.advanceTimersByTimeAsync(250);
      const row16 = document.querySelector('.transcript-item[data-item-id="item-16"]');
      expect(row16).not.toBeNull();
      expect(resizeObserver.triggerFor(row16, 120)).toBe(true);
      await tick();
      expect(transcript.scrollTop).toBe(1626);

      await vi.advanceTimersByTimeAsync(300);
      // Prove the 300ms clear ran out: a scroll before the next measurement
      // only changes the outcome when the pending anchor is gone. A stale one
      // would restore item-20 at its old offset (1704); the fresh anchor
      // captured at the new position lands elsewhere (1728).
      transcript.scrollTop = 1650;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(1650);
      const row17 = document.querySelector('.transcript-item[data-item-id="item-17"]');
      expect(row17).not.toBeNull();
      expect(resizeObserver.triggerFor(row17, 150)).toBe(true);
      await tick();
      expect(transcript.scrollTop).toBe(1728);
    } finally {
      vi.useRealTimers();
    }
  });

  it("cancels a pending anchor restoration when a user gesture begins", async () => {
    const env = await setupAnchorLifecycleTranscript();
    const { transcript, resizeObserver, setWidth } = env;
    setWidth(500);
    window.dispatchEvent(new Event("resize"));
    await tick();
    expect(transcript.scrollTop).toBe(1500);

    transcript.dispatchEvent(pointerEvent("pointerdown", 1));
    const row15 = document.querySelector('.transcript-item[data-item-id="item-15"]');
    expect(row15).not.toBeNull();
    expect(resizeObserver.triggerFor(row15, 150)).toBe(true);
    await tick();
    // The finger owns the scroll: the pending width anchor is cancelled and
    // the fresh correction is collected rather than applied under the finger.
    expect(transcript.scrollTop).toBe(1500);
  });

  it("applies the correction a pointer gesture held back once it ends", async () => {
    const env = await setupAnchorLifecycleTranscript();
    const { transcript, resizeObserver, setWidth } = env;
    setWidth(500);
    window.dispatchEvent(new Event("resize"));
    await tick();
    expect(transcript.scrollTop).toBe(1500);

    transcript.dispatchEvent(pointerEvent("pointerdown", 1));
    const row15 = document.querySelector('.transcript-item[data-item-id="item-15"]');
    expect(row15).not.toBeNull();
    expect(resizeObserver.triggerFor(row15, 150)).toBe(true);
    await tick();
    expect(transcript.scrollTop).toBe(1500);

    window.dispatchEvent(pointerEvent("pointerup", 1));
    await tick();
    // The finger lifted: the collected difference moves the scroll position
    // by exactly the growth above the first visible entry.
    expect(transcript.scrollTop).toBe(1578);
  });

  it("drops the correction a gesture collected when the width changes", async () => {
    const env = await setupAnchorLifecycleTranscript();
    const { transcript, resizeObserver, setWidth } = env;
    setWidth(500);
    window.dispatchEvent(new Event("resize"));
    await tick();
    expect(transcript.scrollTop).toBe(1500);

    transcript.dispatchEvent(pointerEvent("pointerdown", 1));
    const row15 = document.querySelector('.transcript-item[data-item-id="item-15"]');
    expect(row15).not.toBeNull();
    expect(resizeObserver.triggerFor(row15, 150)).toBe(true);
    await tick();
    // The finger owns the scroll: the correction is collected, not applied.
    expect(transcript.scrollTop).toBe(1500);

    // The width changes while the finger holds it: the collected sums belong
    // to the heights that are now cleared, so they are dropped. The width
    // change's own anchor re-positions the scroll on the cleared heights.
    setWidth(700);
    window.dispatchEvent(new Event("resize"));
    await tick();
    const beforeLift = transcript.scrollTop;

    window.dispatchEvent(pointerEvent("pointerup", 1));
    await tick();
    // The lift applies nothing: the stale sum would move the scroll past the
    // position the width change settled on.
    expect(transcript.scrollTop).toBe(beforeLift);
  });

  it("holds a fast upward swipe's correction while its momentum runs and applies it once the scroll settles", async () => {
    const env = await setupMomentumTranscript();
    const { transcript, resizeObserver } = env;
    vi.useFakeTimers();
    try {
      // The reader swipes up from 1500 to 900.
      transcript.dispatchEvent(new Event("touchstart", { bubbles: true }));
      transcript.dispatchEvent(new Event("touchmove", { bubbles: true }));
      transcript.scrollTop = 900;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(900);

      // The finger lifts and the swipe runs on as momentum, which the browser
      // reports only as scroll events: the page must not move the viewport
      // against it.
      transcript.dispatchEvent(new Event("touchend", { bubbles: true }));
      await tick();
      expect(transcript.scrollTop).toBe(900);
      for (const top of [800, 720]) {
        transcript.scrollTop = top;
        transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
        await tick();
        expect(transcript.scrollTop).toBe(top);
      }

      // Rows above the reader mount and measure far taller than their 72px
      // estimate: held, not applied under the fling.
      for (const [itemId, height] of [
        ["item-3", 500],
        ["item-4", 500],
      ]) {
        const row = transcriptRow(transcript, itemId);
        expect(row).not.toBeNull();
        expect(resizeObserver.triggerFor(row, height)).toBe(true);
        await tick();
        await flushApp();
        expect(transcript.scrollTop).toBe(720);
      }

      // More momentum: the hold lasts until the scroll events stop.
      transcript.scrollTop = 700;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await vi.advanceTimersByTimeAsync(100);
      await tick();
      expect(transcript.scrollTop).toBe(700);

      // The scroll settles. The anchor is the entry at the top of the viewport
      // in the layout as it stands (item-4, whose top is 72 + 72 + 500 = 644),
      // and the two rows above it grew by 428, so it is kept at the offset the
      // held layout gave it: 216 - 700.
      await vi.advanceTimersByTimeAsync(200);
      await tick();
      expect(transcript.scrollTop).toBe(700 + 428);
      expect(644 - transcript.scrollTop).toBe(216 - 700);

      // And nothing moves again: not after more time, not from a row below
      // the reader that measures.
      await vi.advanceTimersByTimeAsync(500);
      await tick();
      await flushApp();
      expect(644 - transcript.scrollTop).toBe(216 - 700);
      const belowRow = transcriptRow(transcript, "item-10");
      expect(belowRow).not.toBeNull();
      expect(resizeObserver.triggerFor(belowRow, 400)).toBe(true);
      await tick();
      await flushApp();
      expect(644 - transcript.scrollTop).toBe(216 - 700);
    } finally {
      vi.useRealTimers();
      env.stream.close();
    }
  });

  it("keeps a scrolled-up reader's place when events arrive during a swipe's momentum", async () => {
    const env = await setupMomentumTranscript();
    const { stream, transcript, resizeObserver } = env;
    vi.useFakeTimers();
    try {
      transcript.dispatchEvent(new Event("touchstart", { bubbles: true }));
      transcript.dispatchEvent(new Event("touchmove", { bubbles: true }));
      transcript.scrollTop = 750;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      const draggedRow = transcriptRow(transcript, "item-3");
      expect(draggedRow).not.toBeNull();
      expect(resizeObserver.triggerFor(draggedRow, 500)).toBe(true);
      await tick();
      expect(transcript.scrollTop).toBe(750);
      transcript.dispatchEvent(new Event("touchend", { bubbles: true }));
      await tick();
      expect(transcript.scrollTop).toBe(750);

      // New events arrive at the tail while the momentum carries the reader
      // further up: the reader stays where they are, neither pulled to the
      // bottom nor moved by the row measured above them.
      for (const [top, seq] of [
        [700, 41],
        [650, 42],
      ]) {
        transcript.scrollTop = top;
        transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
        await tick();
        stream.push(frameBody([sseFrame(seq, "notice", { message: `late ${seq}` })]));
        await flushApp();
        expect(document.querySelector(".new-messages-status")).toHaveTextContent(
          "New messages below",
        );
        expect(transcript.scrollTop).toBe(top);
      }

      // A row above the reader measures while the momentum is still running.
      const momentumRow = transcriptRow(transcript, "item-4");
      expect(momentumRow).not.toBeNull();
      expect(resizeObserver.triggerFor(momentumRow, 500)).toBe(true);
      await tick();
      await flushApp();
      expect(transcript.scrollTop).toBe(650);

      // The scroll settles: one correction, anchored on the entry at the top
      // of the viewport now (item-4, at 644), the two rows above it having
      // grown by 428 — not a jump to the tail the new events landed on.
      await vi.advanceTimersByTimeAsync(300);
      await tick();
      await flushApp();
      expect(644 - transcript.scrollTop).toBe(216 - 650);
      expect(transcript.scrollTop).toBeLessThan(2000);
    } finally {
      vi.useRealTimers();
      stream.close();
    }
  });

  it("keeps a held correction when a trim removes rows during the momentum", async () => {
    const env = await setupMomentumTranscript({
      total: MAX_RETAINED_ITEMS,
      scrollHeight: 100_000,
      scrollTopTo: 50_000,
    });
    const { stream, transcript, resizeObserver } = env;
    vi.useFakeTimers();
    try {
      transcript.dispatchEvent(new Event("touchstart", { bubbles: true }));
      transcript.dispatchEvent(new Event("touchmove", { bubbles: true }));
      transcript.scrollTop = 49_000;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      const row = transcriptRow(transcript, "item-673");
      expect(row).not.toBeNull();
      expect(resizeObserver.triggerFor(row, 150)).toBe(true);
      await tick();
      transcript.dispatchEvent(new Event("touchend", { bubbles: true }));
      await tick();
      expect(transcript.scrollTop).toBe(49_000);

      transcript.scrollTop = 48_500;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(48_500);

      // An event lands while the momentum runs: the transcript trims its
      // oldest row and anchors the scroll for the height it carried, which is
      // the only correction this momentum gets.
      stream.push(
        frameBody([sseFrame(MAX_RETAINED_ITEMS + 1, "notice", { message: "trimmed" })]),
      );
      await flushApp();
      expect(transcript.scrollTop).toBe(48_500 - WINDOW_ESTIMATE_HEIGHT);

      await vi.advanceTimersByTimeAsync(300);
      await tick();
      await flushApp();
      expect(transcript.scrollTop).toBe(48_500 - WINDOW_ESTIMATE_HEIGHT);
    } finally {
      vi.useRealTimers();
      stream.close();
    }
  });

  it("applies a held correction when the momentum scroll re-arms after a janky frame", async () => {
    const env = await setupMomentumTranscript();
    const { transcript, resizeObserver } = env;
    vi.useFakeTimers();
    try {
      transcript.dispatchEvent(new Event("touchstart", { bubbles: true }));
      transcript.dispatchEvent(new Event("touchmove", { bubbles: true }));
      transcript.scrollTop = 1200;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      const firstRow = transcriptRow(transcript, "item-14");
      expect(firstRow).not.toBeNull();
      expect(resizeObserver.triggerFor(firstRow, 150)).toBe(true);
      await tick();
      transcript.dispatchEvent(new Event("touchend", { bubbles: true }));
      await tick();

      // A frame long enough for the quiet window to pass ends the hold and the
      // correction it carried lands.
      await vi.advanceTimersByTimeAsync(200);
      await tick();
      expect(transcript.scrollTop).toBe(1200 + 78);

      // The fling is still running: the next scroll event re-arms the hold,
      // so a row measured under it is held rather than applied.
      transcript.scrollTop = 1100;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      expect(transcript.scrollTop).toBe(1100);
      const secondRow = transcriptRow(transcript, "item-8");
      expect(secondRow).not.toBeNull();
      expect(resizeObserver.triggerFor(secondRow, 300)).toBe(true);
      await tick();
      await flushApp();
      expect(transcript.scrollTop).toBe(1100);

      // The fling ends and the correction lands once more: item-13 is the entry
      // at the top of the viewport now, at 1092, and the row above it grew 228.
      await vi.advanceTimersByTimeAsync(200);
      await tick();
      expect(transcript.scrollTop).toBe(1100 + 228);
      expect(1092 - transcript.scrollTop).toBe(864 - 1100);
    } finally {
      vi.useRealTimers();
      env.stream.close();
    }
  });

  it.each(["touchcancel", "pointercancel"])(
    "ends a cancelled %s without holding the correction for a momentum",
    async (cancelType) => {
      const env = await setupMomentumTranscript();
      const { transcript, resizeObserver } = env;
      vi.useFakeTimers();
      try {
        if (cancelType === "touchcancel") {
          transcript.dispatchEvent(new Event("touchstart", { bubbles: true }));
          transcript.dispatchEvent(new Event("touchmove", { bubbles: true }));
        } else {
          transcript.dispatchEvent(pointerEvent("pointerdown", 1, true, "touch"));
        }
        transcript.scrollTop = 1200;
        transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
        await tick();
        const row = transcriptRow(transcript, "item-14");
        expect(row).not.toBeNull();
        expect(resizeObserver.triggerFor(row, 150)).toBe(true);
        await tick();
        expect(transcript.scrollTop).toBe(1200);

        if (cancelType === "touchcancel") {
          transcript.dispatchEvent(new Event("touchcancel", { bubbles: true }));
        } else {
          window.dispatchEvent(pointerEvent("pointercancel", 1, false, "touch"));
        }
        await tick();
        // No momentum follows a cancel, so the held correction lands at once
        // and does not wait on a quiet window.
        expect(transcript.scrollTop).toBe(1200 + 78);
        await vi.advanceTimersByTimeAsync(400);
        await tick();
        expect(transcript.scrollTop).toBe(1200 + 78);
      } finally {
        vi.useRealTimers();
        env.stream.close();
      }
    },
  );

  it("holds a touch pointer's correction at pointerup for the momentum after it, unlike a mouse drag", async () => {
    const env = await setupMomentumTranscript();
    const { transcript, resizeObserver } = env;
    vi.useFakeTimers();
    try {
      transcript.dispatchEvent(pointerEvent("pointerdown", 1, true, "touch"));
      transcript.scrollTop = 1200;
      transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
      await tick();
      const row = transcriptRow(transcript, "item-14");
      expect(row).not.toBeNull();
      expect(resizeObserver.triggerFor(row, 150)).toBe(true);
      await tick();
      expect(transcript.scrollTop).toBe(1200);

      window.dispatchEvent(pointerEvent("pointerup", 1, false, "touch"));
      await tick();
      expect(transcript.scrollTop).toBe(1200);

      await vi.advanceTimersByTimeAsync(300);
      await tick();
      expect(transcript.scrollTop).toBe(1200 + 78);
    } finally {
      vi.useRealTimers();
      env.stream.close();
    }
  });

  it("keeps an id-less tool call's card after the retained rows trim", async () => {
    capturePollTimer();
    const frames = [
      sseFrame(1, "tool_start", { name: "first" }),
      sseFrame(2, "tool_start", { name: "second" }),
    ];
    for (let index = 0; index < MAX_RETAINED_ITEMS - 1; index += 1) {
      frames.push(sseFrame(3 + index, "notice", { message: `filler ${index}` }));
    }
    frames.push(sseFrame(MAX_RETAINED_ITEMS + 2, "tool_start", { name: "third" }));
    installSingleStream(controllableSseResponseFromFrames(frames));

    render(App);
    await waitFor(() =>
      expect(document.querySelector(".transcript-item")).not.toBeNull(),
    );
    const transcript = document.querySelector("#transcript");
    defineTranscriptGeometry(transcript, {
      clientHeight: 400,
      scrollHeight: MAX_RETAINED_ITEMS * WINDOW_ESTIMATE_HEIGHT,
      scrollTop: MAX_RETAINED_ITEMS * WINDOW_ESTIMATE_HEIGHT,
    });
    scrollTranscriptUser(transcript, MAX_RETAINED_ITEMS * WINDOW_ESTIMATE_HEIGHT);
    await waitFor(() =>
      expect(document.querySelector(".activity-summary")).not.toBeNull(),
    );
    // The last call sits in a section of its own, collapsed until the reader
    // lists it.
    const summaries = document.querySelectorAll(".activity-summary");
    await fireEvent.click(summaries[summaries.length - 1]);
    await waitFor(() => {
      const names = Array.from(document.querySelectorAll(".tool-name")).map(
        (element) => element.textContent,
      );
      expect(names).toContain("third");
    });
  });

  it("keeps the first visible entry in place when rows above it are measured", async () => {
    capturePollTimer();
    const stream = controllableSse();
    const { getStreamCalls } = installSingleStream(stream.response);
    render(App);
    await waitFor(() => expect(getStreamCalls()).toBe(1));

    // Every entry measures far above the 72px estimate once its row mounts.
    const heightsById = {};
    for (let index = 1; index <= MAX_RETAINED_ITEMS; index += 1) {
      heightsById["item-" + index] = 300;
    }
    mockItemRects(heightsById);
    const initialFrames = [];
    for (let seq = 1; seq <= MAX_RETAINED_ITEMS; seq += 1) {
      initialFrames.push(sseFrame(seq, "notice", { message: "entry " + seq }));
    }
    stream.push(frameBody(initialFrames));
    await waitFor(() =>
      expect(document.querySelector(".transcript-item")).toHaveTextContent("entry 1"),
    );
    // Let the initial mount settle: the rows that measured during it are the
    // ones already at their real height when the scroll jumps mid-transcript.
    await flushApp();
    const initialCount = mountedCount();
    expect(initialCount).toBeGreaterThan(0);

    const transcript = document.querySelector("#transcript");
    defineTranscriptGeometry(transcript, {
      clientHeight: 400,
      scrollHeight: 100_000,
      scrollTop: 50_000,
    });
    scrollTranscriptUser(transcript, 50_000);
    await tick();

    // The correction's contract: the entry the reader had at the top stays
    // at the top, so the scroll position must end up wherever that entry
    // sits in the final layout — wherever the measurements above it put it.
    const beforeHeights = Array.from({ length: MAX_RETAINED_ITEMS }, (_, i) =>
      i < initialCount ? 300 : WINDOW_ESTIMATE_HEIGHT,
    );
    const anchor = captureAnchor(beforeHeights, 50_000);
    expect(anchor).not.toBeNull();
    await waitFor(() => {
      // The anchor's place in the final layout: the top spacer carries every
      // grown row above the window, the mounted rows carry the rest.
      const topSpacer =
        Number.parseInt(
          document.querySelector(".transcript-spacer-top").style.height,
          10,
        ) || 0;
      const rows = Array.from(document.querySelectorAll(".transcript-item"));
      // Item ids are 1-based (`item-1` is index 0), so the rows before the
      // anchor are the ones numbered `<= anchor.index`.
      const above = rows.filter(
        (row) => Number(row.dataset.itemId.slice("item-".length)) <= anchor.index,
      ).length;
      const anchorTop = topSpacer + above * 300;
      expect(Math.abs(transcript.scrollTop - (anchorTop - anchor.offset))).toBeLessThan(
        4,
      );
    });
  });
});

function pointerEvent(type, pointerId, bubbles = true, pointerType = "mouse") {
  const event = new Event(type, { bubbles });
  Object.defineProperty(event, "pointerId", { value: pointerId });
  Object.defineProperty(event, "pointerType", { value: pointerType });
  return event;
}

function transcriptRow(transcript, itemId) {
  return transcript.querySelector(`.transcript-item[data-item-id="${itemId}"]`);
}

// A transcript scrolled up off its tail, with every row still at the estimate
// height: the test moves the scroll position and reports the heights it wants,
// the way a swipe moves the viewport and the rows that mount report theirs.
async function setupMomentumTranscript({
  total = 40,
  scrollHeight: mockScrollHeight = 3000,
  scrollTopTo = 1500,
} = {}) {
  capturePollTimer();
  const stream = controllableSse();
  const { getStreamCalls } = installSingleStream(stream.response);
  const resizeObserver = installMockResizeObserver();
  render(App);
  await waitFor(() => expect(getStreamCalls()).toBe(1));
  const frames = [];
  for (let index = 0; index < total; index += 1) {
    frames.push(sseFrame(index + 1, "notice", { message: `swipe ${index}` }));
  }
  stream.push(frameBody(frames));
  await waitFor(() =>
    expect(document.querySelector(".transcript-item")).not.toBeNull(),
  );
  const transcript = document.querySelector("#transcript");
  let scrollHeight = mockScrollHeight;
  let top = 0;
  const clientHeight = 400;
  const maxTop = () => Math.max(0, scrollHeight - clientHeight);
  Object.defineProperty(transcript, "clientHeight", {
    configurable: true,
    get: () => clientHeight,
  });
  Object.defineProperty(transcript, "scrollHeight", {
    configurable: true,
    get: () => scrollHeight,
  });
  Object.defineProperty(transcript, "scrollTop", {
    configurable: true,
    get: () => top,
    set: (value) => {
      top = Math.max(0, Math.min(Number(value) || 0, maxTop()));
    },
  });
  scrollTranscriptUser(transcript, maxTop());
  await tick();
  await tick();
  scrollTranscriptUser(transcript, scrollTopTo);
  await tick();
  return { stream, transcript, resizeObserver };
}

async function flushApp() {
  for (let round = 0; round < 5; round += 1) {
    for (let index = 0; index < 8; index += 1) {
      await Promise.resolve();
    }
    await tick();
  }
}

function dispatchWheel(transcript, deltaY) {
  const wheel = new Event("wheel", { bubbles: true });
  Object.defineProperty(wheel, "deltaY", { value: deltaY });
  transcript.dispatchEvent(wheel);
}

async function setupGestureTranscript(total = 40, initialScrollHeight = 3000) {
  capturePollTimer();
  const stream = controllableSse();
  const { getStreamCalls } = installSingleStream(stream.response);
  render(App);
  await waitFor(() => expect(getStreamCalls()).toBe(1));
  const frames = [];
  for (let index = 0; index < total; index += 1) {
    frames.push(sseFrame(index + 1, "notice", { message: `gesture ${index}` }));
  }
  stream.push(frameBody(frames));
  await waitFor(() =>
    expect(document.querySelector(".transcript-item")).not.toBeNull(),
  );
  const transcript = document.querySelector("#transcript");
  let scrollHeight = initialScrollHeight;
  const clientHeight = 400;
  const maxTop = () => Math.max(0, scrollHeight - clientHeight);
  let top = 0;
  Object.defineProperty(transcript, "clientHeight", {
    configurable: true,
    get: () => clientHeight,
  });
  Object.defineProperty(transcript, "scrollHeight", {
    configurable: true,
    get: () => scrollHeight,
  });
  Object.defineProperty(transcript, "scrollTop", {
    configurable: true,
    get: () => top,
    set: (value) => {
      const numeric = Number(value) || 0;
      top = Math.max(0, Math.min(numeric, maxTop()));
    },
  });
  transcript.scrollTop = maxTop();
  transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
  await tick();
  await tick();
  transcript.scrollTop = maxTop();
  return {
    stream,
    transcript,
    get maxTop() {
      return maxTop();
    },
    setScrollHeight(value) {
      scrollHeight = value;
    },
  };
}

function scrollTranscriptUser(transcript, top) {
  const wheel = new Event("wheel", { bubbles: true });
  Object.defineProperty(wheel, "deltaY", { value: -120 });
  transcript.dispatchEvent(wheel);
  transcript.scrollTop = top;
  transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
}

async function setupAnchorLifecycleTranscript() {
  capturePollTimer();
  mockItemRects({});
  const resizeObserver = installMockResizeObserver();
  const frames = [];
  for (let index = 0; index < 40; index += 1) {
    frames.push(sseFrame(index + 1, "notice", { message: `anchor ${index}` }));
  }
  installSingleStream(controllableSseResponseFromFrames(frames));
  render(App);
  await waitFor(() =>
    expect(document.querySelector(".transcript-item")).not.toBeNull(),
  );
  const transcript = document.querySelector("#transcript");
  let currentWidth = 800;
  let scrollTopValue = 0;
  const maxTop = 9_600;
  Object.defineProperty(transcript, "clientWidth", {
    configurable: true,
    get: () => currentWidth,
  });
  Object.defineProperty(transcript, "clientHeight", {
    configurable: true,
    value: 400,
  });
  Object.defineProperty(transcript, "scrollHeight", {
    configurable: true,
    value: 10_000,
  });
  Object.defineProperty(transcript, "scrollTop", {
    configurable: true,
    get: () => scrollTopValue,
    set: (value) => {
      scrollTopValue = Math.max(0, Math.min(Number(value) || 0, maxTop));
    },
  });
  transcript.scrollTop = maxTop;
  transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
  await tick();
  await tick();
  transcript.scrollTop = 1500;
  transcript.dispatchEvent(new Event("scroll", { bubbles: false }));
  await tick();
  return {
    transcript,
    resizeObserver,
    setWidth(value) {
      currentWidth = value;
    },
  };
}

function mockItemRects(heightsByItemId) {
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(
    function getBoundingClientRect() {
      const itemId = this.dataset && this.dataset.itemId;
      const height = itemId
        ? heightsByItemId[itemId] ?? WINDOW_ESTIMATE_HEIGHT
        : 0;
      return {
        x: 0,
        y: 0,
        top: 0,
        left: 0,
        right: 800,
        bottom: height,
        width: 800,
        height,
        toJSON() {
          return this;
        },
      };
    },
  );
}

function installMockResizeObserver() {
  const instances = [];
  class MockResizeObserver {
    constructor(callback) {
      this.callback = callback;
      this.observed = new Set();
      instances.push(this);
    }

    observe(element) {
      this.observed.add(element);
    }

    unobserve(element) {
      this.observed.delete(element);
    }

    disconnect() {
      this.observed.clear();
    }

    trigger(element, height) {
      if (!this.observed.has(element)) return false;
      this.callback([
        {
          target: element,
          contentRect: { height },
          borderBoxSize: [{ blockSize: height }],
        },
      ]);
      return true;
    }
  }
  vi.stubGlobal("ResizeObserver", MockResizeObserver);
  return {
    instances,
    triggerFor(element, height) {
      for (const instance of instances) {
        if (instance.trigger(element, height)) return true;
      }
      return false;
    },
  };
}

function controllableSseResponseFromFrames(frames) {
  const encoder = new TextEncoder();
  const stream = new ReadableStream({
    start(controller) {
      controller.enqueue(encoder.encode(frameBody(frames)));
      controller.close();
    },
  });
  return {
    ok: true,
    status: 200,
    headers: { "content-type": "text/event-stream" },
    body: stream,
  };
}
