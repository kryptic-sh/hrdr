import { render } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import MarkdownText from "../src/lib/MarkdownText.svelte";
import {
  STREAM_MARKDOWN_INTERVAL_MS,
  markdownStats,
  resetMarkdownState,
} from "../src/lib/markdown.js";

describe("MarkdownText streaming and cache behavior", () => {
  beforeEach(() => {
    resetMarkdownState();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("renders closed entries synchronously through the bounded cache", async () => {
    const first = render(MarkdownText, {
      props: { text: "**hello**", streaming: false, entryKey: "closed-1" },
    });
    expect(first.container.querySelector("strong")).toHaveTextContent("hello");
    expect(markdownStats().parses).toBe(1);

    await first.rerender({ text: "**hello**", streaming: false, entryKey: "closed-1" });
    await tick();
    expect(markdownStats().parses).toBe(1);

    first.unmount();
    const second = render(MarkdownText, {
      props: { text: "**hello**", streaming: false, entryKey: "closed-1" },
    });
    expect(second.container.querySelector("strong")).toHaveTextContent("hello");
    expect(markdownStats().parses).toBe(1);
    expect(markdownStats().cacheHits).toBe(1);

    await second.rerender({ text: "**changed**", streaming: false, entryKey: "closed-1" });
    await tick();
    expect(second.container.querySelector("strong")).toHaveTextContent("changed");
    expect(markdownStats().parses).toBe(2);
  });

  it("throttles streaming parses to one per timer window and parses final text immediately", async () => {
    vi.useFakeTimers();
    const view = render(MarkdownText, {
      props: { text: "first delta ", streaming: true, entryKey: "stream-1" },
    });
    await tick();
    expect(markdownStats().parses).toBe(0);

    let latest = "first delta ";
    for (let index = 0; index < 12; index += 1) {
      latest += `**${index}** `;
      await view.rerender({ text: latest, streaming: true, entryKey: "stream-1" });
      await tick();
    }
    expect(markdownStats().parses).toBe(0);

    await vi.advanceTimersByTimeAsync(STREAM_MARKDOWN_INTERVAL_MS);
    await tick();
    expect(markdownStats().parses).toBe(1);
    expect(view.container.querySelectorAll("strong")).toHaveLength(12);
    expect(view.container.querySelectorAll("strong")[11]).toHaveTextContent("11");

    const secondBatch = latest + " **late**";
    await view.rerender({ text: secondBatch, streaming: true, entryKey: "stream-1" });
    await view.rerender({ text: secondBatch + " **later**", streaming: true, entryKey: "stream-1" });
    await tick();
    expect(markdownStats().parses).toBe(1);
    await vi.advanceTimersByTimeAsync(STREAM_MARKDOWN_INTERVAL_MS);
    await tick();
    expect(markdownStats().parses).toBe(2);
    expect(view.container.querySelectorAll("strong")).toHaveLength(14);

    const finalText = secondBatch + " **later** **done**";
    await view.rerender({ text: finalText, streaming: false, entryKey: "stream-1" });
    await tick();
    expect(markdownStats().parses).toBe(3);
    expect(view.container.querySelectorAll("strong")[14]).toHaveTextContent("done");
    assertFinalCached(view.unmount, finalText);
  });

  it("cleans up a pending streaming timer on destroy", async () => {
    vi.useFakeTimers();
    const clearTimeoutSpy = vi.spyOn(globalThis, "clearTimeout");
    const view = render(MarkdownText, {
      props: { text: "pending", streaming: true, entryKey: "stream-destroy" },
    });
    await tick();
    await view.rerender({
      text: "pending more",
      streaming: true,
      entryKey: "stream-destroy",
    });
    await tick();
    expect(markdownStats().parses).toBe(0);
    expect(vi.getTimerCount()).toBe(1);
    view.unmount();
    expect(clearTimeoutSpy).toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(0);
    await vi.advanceTimersByTimeAsync(STREAM_MARKDOWN_INTERVAL_MS * 4);
    expect(markdownStats().parses).toBe(0);
  });
});

function assertFinalCached(unmount, finalText) {
  unmount();
  const statsBefore = markdownStats();
  const remounted = render(MarkdownText, {
    props: { text: finalText, streaming: false, entryKey: "stream-1" },
  });
  const strongs = remounted.container.querySelectorAll("strong");
  expect(strongs[strongs.length - 1]).toHaveTextContent("done");
  expect(markdownStats().parses).toBe(statsBefore.parses);
  expect(markdownStats().cacheHits).toBe(statsBefore.cacheHits + 1);
  remounted.unmount();
}
