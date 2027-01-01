import { render, waitFor } from "@testing-library/svelte";
import { beforeEach, describe, expect, it, vi } from "vitest";
import TranscriptItem from "../src/lib/TranscriptItem.svelte";
import TranscriptRow from "../src/lib/TranscriptRow.svelte";
import { resetMarkdownState } from "../src/lib/markdown.js";

function makeItem(overrides) {
  return {
    id: "item-1",
    type: "assistant",
    text: "",
    ...overrides,
  };
}

describe("TranscriptItem render matrix", () => {
  beforeEach(() => {
    resetMarkdownState();
  });

  it("renders markdown in assistant, user, reasoning, notice and error entries", async () => {
    const assistant = render(TranscriptItem, {
      props: {
        item: makeItem({
          id: "a1",
          type: "assistant",
          text: "# Plan\n\n**bold** and `code`\n\n```js\nlet x = 1;\n```",
        }),
        onAskReply: vi.fn(),
      },
    });
    expect(assistant.container.querySelector(".msg-assistant h1")).toHaveTextContent("Plan");
    expect(assistant.container.querySelector(".msg-assistant strong")).toHaveTextContent("bold");
    expect(assistant.container.querySelector(".msg-assistant pre code")).toHaveClass("language-js");
    assistant.unmount();

    const user = render(TranscriptItem, {
      props: {
        item: makeItem({ id: "u1", type: "user", text: "_emphasis_ and [link](https://example.com)" }),
        onAskReply: vi.fn(),
      },
    });
    expect(user.container.querySelector(".msg-user em")).toHaveTextContent("emphasis");
    const link = user.container.querySelector(".msg-user a");
    expect(link).toHaveAttribute("target", "_blank");
    expect(link).toHaveAttribute("rel", "noopener noreferrer");
    user.unmount();

    const reasoning = render(TranscriptItem, {
      props: {
        item: makeItem({ id: "r1", type: "reasoning", text: "~~old~~ **new**" }),
        onAskReply: vi.fn(),
      },
    });
    expect(reasoning.container.querySelector(".reasoning-body del")).toHaveTextContent("old");
    expect(reasoning.container.querySelector(".reasoning-body strong")).toHaveTextContent("new");
    reasoning.unmount();

    const notice = render(TranscriptItem, {
      props: {
        item: makeItem({ id: "n1", type: "notice", text: "> heads up" }),
        onAskReply: vi.fn(),
      },
    });
    expect(notice.container.querySelector(".notice-card blockquote")).toHaveTextContent("heads up");
    notice.unmount();

    const error = render(TranscriptItem, {
      props: {
        item: makeItem({ id: "e1", type: "error", text: "**Turn failed**" }),
        onAskReply: vi.fn(),
      },
    });
    expect(error.container.querySelector(".error-card strong")).toHaveTextContent("Turn failed");
    error.unmount();
  });

  it("keeps tool, usage, turn-divider, transcript-notice and ask entries plain", () => {
    const tool = render(TranscriptItem, {
      props: {
        item: makeItem({
          id: "t1",
          type: "tool",
          name: "read",
          status: "ok",
          args: "**args** <img src=x onerror=alert(1)>",
          result: "`result`",
        }),
        onAskReply: vi.fn(),
      },
    });
    // Args that are not the JSON object a card reads fall back to the generic
    // card: one clipped, escaped arg line and the output block.
    expect(tool.container.querySelector(".generic-value")).toHaveTextContent(
      "**args** <img src=x onerror=alert(1)>",
    );
    const pres = Array.from(tool.container.querySelectorAll(".tool-pre"));
    expect(pres).toHaveLength(1);
    expect(pres[0]).toHaveTextContent("`result`");
    expect(tool.container.querySelector(".tool-card strong")).toBeNull();
    expect(tool.container.querySelector(".tool-card img")).toBeNull();
    expect(tool.container.querySelector(".tool-card h1")).toBeNull();
    expect(tool.container.querySelector(".tool-card code")).toBeNull();
    tool.unmount();

    const usage = render(TranscriptItem, {
      props: {
        item: makeItem({ id: "us1", type: "usage", text: "**usage**" }),
        onAskReply: vi.fn(),
      },
    });
    expect(usage.container.querySelector(".usage-pill")).toHaveTextContent("**usage**");
    expect(usage.container.querySelector(".usage-pill strong")).toBeNull();
    usage.unmount();

    const divider = render(TranscriptItem, {
      props: {
        item: makeItem({ id: "d1", type: "turn-divider", text: "# Turn started" }),
        onAskReply: vi.fn(),
      },
    });
    expect(divider.container.querySelector(".turn-divider")).toHaveTextContent("# Turn started");
    expect(divider.container.querySelector(".turn-divider h1")).toBeNull();
    divider.unmount();

    const transcriptNotice = render(TranscriptItem, {
      props: {
        item: makeItem({
          id: "tn1",
          type: "transcript-notice",
          noticeKind: "offline",
          text: "**offline**",
        }),
        onAskReply: vi.fn(),
      },
    });
    const noticeEl = transcriptNotice.container.querySelector(".notice-card");
    expect(noticeEl).toHaveTextContent("**offline**");
    expect(noticeEl).toHaveAttribute("data-kind", "offline");
    expect(noticeEl.querySelector("strong")).toBeNull();
    transcriptNotice.unmount();

    const ask = render(TranscriptItem, {
      props: {
        item: makeItem({
          id: "q1",
          type: "ask",
          requestId: "req-1",
          question: "**Pick**",
          options: ["_A_"],
          status: "",
          pending: false,
        }),
        onAskReply: vi.fn(),
      },
    });
    expect(ask.container.querySelector(".interactive-question")).toHaveTextContent("**Pick**");
    expect(ask.container.querySelector(".interactive-actions")).toHaveTextContent("_A_");
    expect(ask.container.querySelector(".interactive-card strong")).toBeNull();
    expect(ask.container.querySelector(".interactive-card em")).toBeNull();
    ask.unmount();
  });
});

describe("TranscriptRow measurement fallback", () => {
  beforeEach(() => {
    resetMarkdownState();
  });

  it("re-measures row changes through MutationObserver when ResizeObserver is unavailable", async () => {
    vi.stubGlobal("ResizeObserver", undefined);
    const disconnectSpy = vi.spyOn(MutationObserver.prototype, "disconnect");
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(
      function getBoundingClientRect() {
        const height = this.classList?.contains("transcript-item")
          ? 40 + (this.textContent?.length || 0)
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
    const onMeasure = vi.fn();
    const view = render(TranscriptRow, {
      props: {
        item: { id: "row-fallback", type: "assistant", text: "alpha" },
        onAskReply: vi.fn(),
        streaming: false,
        onMeasure,
        measureEpoch: 0,
      },
    });
    const row = view.container.querySelector(".transcript-item");
    await waitFor(() =>
      expect(onMeasure).toHaveBeenCalledWith(
        "row-fallback",
        40 + row.textContent.length,
      ),
    );
    await view.rerender({
      item: { id: "row-fallback", type: "assistant", text: "alpha **more content**" },
      onAskReply: vi.fn(),
      streaming: false,
      onMeasure,
      measureEpoch: 0,
    });
    await waitFor(() => {
      const lastCall = onMeasure.mock.calls[onMeasure.mock.calls.length - 1];
      expect(lastCall).toEqual([
        "row-fallback",
        40 + row.textContent.length,
      ]);
      expect(lastCall[1]).toBeGreaterThan(45);
    });
    view.unmount();
    expect(disconnectSpy).toHaveBeenCalled();
  });

  it("re-measures MutationObserver fallback when details open attributes change", async () => {
    vi.stubGlobal("ResizeObserver", undefined);
    const disconnectSpy = vi.spyOn(MutationObserver.prototype, "disconnect");
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(
      function getBoundingClientRect() {
        if (!this.classList?.contains("transcript-item")) {
          return { x: 0, y: 0, top: 0, left: 0, right: 800, bottom: 0, width: 800, height: 0 };
        }
        const details = this.querySelector("details");
        const height = details?.hasAttribute("open") ? 200 : 60;
        return { x: 0, y: 0, top: 0, left: 0, right: 800, bottom: height, width: 800, height };
      },
    );
    const onMeasure = vi.fn();
    const view = render(TranscriptRow, {
      props: {
        item: { id: "row-details", type: "reasoning", text: "thinking" },
        onAskReply: vi.fn(),
        streaming: false,
        onMeasure,
        measureEpoch: 0,
      },
    });
    await waitFor(() =>
      expect(onMeasure).toHaveBeenCalledWith("row-details", 60),
    );
    const details = view.container.querySelector("details");
    expect(details).not.toBeNull();
    details.setAttribute("open", "");
    await waitFor(() =>
      expect(onMeasure).toHaveBeenLastCalledWith("row-details", 200),
    );
    view.unmount();
    expect(disconnectSpy).toHaveBeenCalled();
  });

  it("prefers borderBoxSize and falls back to contentRect for ResizeObserver entries", async () => {
    const observers = [];
    class MockResizeObserver {
      constructor(callback) {
        this.callback = callback;
        this.observed = [];
        observers.push(this);
      }

      observe(element) {
        this.observed.push(element);
      }

      disconnect() {
        this.observed = [];
      }
    }
    vi.stubGlobal("ResizeObserver", MockResizeObserver);
    const onMeasure = vi.fn();
    const view = render(TranscriptRow, {
      props: {
        item: { id: "row-ro", type: "assistant", text: "x" },
        onAskReply: vi.fn(),
        streaming: false,
        onMeasure,
        measureEpoch: 0,
      },
    });
    expect(observers).toHaveLength(1);
    expect(observers[0].observed).toHaveLength(1);
    observers[0].callback([
      { borderBoxSize: [], contentRect: { height: 123 } },
    ]);
    expect(onMeasure).toHaveBeenLastCalledWith("row-ro", 123);
    observers[0].callback([
      { borderBoxSize: [{ blockSize: 88 }], contentRect: { height: 123 } },
    ]);
    expect(onMeasure).toHaveBeenLastCalledWith("row-ro", 88);
    view.unmount();
    expect(observers[0].observed).toEqual([]);
  });
});
