import { describe, expect, it } from "vitest";
import {
  MAX_RETAINED_ITEMS,
  WINDOW_ESTIMATE_HEIGHT,
  WINDOW_FALLBACK_VIEWPORT,
  WINDOW_OVERSCAN,
  anchoredScrollTop,
  captureAnchor,
  computeWindow,
  scrollTopForAnchor,
  totalHeightBefore,
  trimmedItemCount,
} from "../src/lib/window.js";

describe("transcript window helpers", () => {
  it("bounds the mounted window while preserving spacer geometry", () => {
    const total = 500;
    const maxMounted =
      Math.ceil(WINDOW_FALLBACK_VIEWPORT / WINDOW_ESTIMATE_HEIGHT) +
      2 * WINDOW_OVERSCAN +
      2;

    for (const scrollTop of [0, 10_000, 25_000, 100_000]) {
      const window = computeWindow(total, scrollTop, WINDOW_FALLBACK_VIEWPORT);
      const mounted = window.end - window.start;
      expect(mounted).toBeGreaterThan(0);
      expect(mounted).toBeLessThanOrEqual(maxMounted);
      expect(window.topSpacer).toBe(window.start * WINDOW_ESTIMATE_HEIGHT);
      expect(window.bottomSpacer).toBe((total - window.end) * WINDOW_ESTIMATE_HEIGHT);
      expect(
        window.topSpacer / WINDOW_ESTIMATE_HEIGHT +
          mounted +
          window.bottomSpacer / WINDOW_ESTIMATE_HEIGHT,
      ).toBe(total);
      expect(window.totalHeight).toBe(total * WINDOW_ESTIMATE_HEIGHT);
    }
  });

  it("shifts the window downward as scrollTop increases and clamps at the end", () => {
    const top = computeWindow(1000, 0, WINDOW_FALLBACK_VIEWPORT);
    const middle = computeWindow(1000, 200 * WINDOW_ESTIMATE_HEIGHT, WINDOW_FALLBACK_VIEWPORT);
    const end = computeWindow(1000, 1000 * WINDOW_ESTIMATE_HEIGHT, WINDOW_FALLBACK_VIEWPORT);
    expect(middle.start).toBeGreaterThan(top.start);
    expect(middle.end).toBeGreaterThan(top.end);
    expect(end.end).toBe(1000);
    expect(end.bottomSpacer).toBe(0);
    expect(end.start).toBeLessThanOrEqual(end.end);
    expect(computeWindow(0, 0, 0)).toMatchObject({
      start: 0,
      end: 0,
      topSpacer: 0,
      bottomSpacer: 0,
      totalHeight: 0,
    });
  });

  it("keeps a tall visible first item mounted using measured heights", () => {
    const heights = [800, ...Array(29).fill(WINDOW_ESTIMATE_HEIGHT)];
    const window = computeWindow(heights, 648, 400);
    expect(window.start).toBe(0);
    expect(window.end).toBe(13);
    expect(window.topSpacer).toBe(0);
    expect(window.totalHeight).toBe(800 + 29 * WINDOW_ESTIMATE_HEIGHT);
    expect(window.bottomSpacer).toBe(
      window.totalHeight - (800 + 12 * WINDOW_ESTIMATE_HEIGHT),
    );
  });

  it("computes offsets and binary-search bounds from variable measured heights", () => {
    const heights = Array.from({ length: 32 }, (_, index) =>
      index === 5 ? 500 : 80 + (index % 4) * 20,
    );
    const total = heights.reduce((sum, height) => sum + height, 0);
    const offsets = [0];
    for (const height of heights) {
      offsets.push(offsets[offsets.length - 1] + height);
    }
    const scrollTop = offsets[12] - 40;
    const viewport = 300;
    const window = computeWindow(heights, scrollTop, viewport);

    expect(window.topSpacer).toBe(offsets[window.start]);
    expect(window.bottomSpacer).toBe(total - offsets[window.end]);
    expect(window.totalHeight).toBe(total);
    expect(window.start).toBeLessThanOrEqual(12);
    expect(window.end).toBeGreaterThan(12);
    expect(window.end - window.start).toBeLessThanOrEqual(
      Math.ceil(viewport / 80) + 2 * WINDOW_OVERSCAN + 4,
    );
    expect(window.topSpacer + (offsets[window.end] - offsets[window.start]) + window.bottomSpacer).toBe(
      total,
    );
  });

  it("falls back to the estimate height for missing or invalid measurements", () => {
    const window = computeWindow([0, null, undefined, 240], 0, 200);
    expect(window.totalHeight).toBe(3 * WINDOW_ESTIMATE_HEIGHT + 240);
  });

  it("captures a scroll anchor and restores its offset after heights change", () => {
    const heightsBefore = [80, 80, 200, 80, 300, 80];
    const offsetBefore = [];
    let sum = 0;
    for (const height of heightsBefore) {
      offsetBefore.push(sum);
      sum += height;
    }
    const anchor = captureAnchor(heightsBefore, offsetBefore[3] + 25);
    expect(anchor).toEqual({ index: 3, offset: -25 });
    const heightsAfter = [120, 60, 350, 60, 120];
    const scrollAfter = scrollTopForAnchor(heightsAfter, anchor.index, anchor.offset);
    const newOffsets = [];
    let running = 0;
    for (const height of heightsAfter) {
      newOffsets.push(running);
      running += height;
    }
    expect(scrollAfter).toBe(newOffsets[3] + 25);
    expect(captureAnchor([], 100)).toBeNull();
    expect(scrollTopForAnchor([], 0, 0)).toBe(0);
    expect(scrollTopForAnchor([100, 100], 9, 0)).toBe(0);
  });

  it("reports retention overflow and anchors scroll by removed height", () => {
    expect(trimmedItemCount(MAX_RETAINED_ITEMS - 1)).toBe(0);
    expect(trimmedItemCount(MAX_RETAINED_ITEMS + 5)).toBe(5);
    expect(anchoredScrollTop(5000, 450, false)).toBe(4550);
    expect(anchoredScrollTop(5000, 450, true)).toBe(5000);
    expect(anchoredScrollTop(100, 450, false)).toBe(0);
    expect(anchoredScrollTop(5000, 0, false)).toBe(5000);
  });
});

describe("totalHeightBefore", () => {
  it("sums the heights of the entries before an index", () => {
    expect(totalHeightBefore([10, 20, 30], 0)).toBe(0);
    expect(totalHeightBefore([10, 20, 30], 2)).toBe(30);
    expect(totalHeightBefore([10, 20, 30], 3)).toBe(60);
  });

  it("clamps out-of-range indexes and treats unmeasured entries as the estimate", () => {
    expect(totalHeightBefore([10, 20], -5)).toBe(0);
    expect(totalHeightBefore([10, 20], 99)).toBe(30);
    expect(totalHeightBefore([10, undefined], 2)).toBe(10 + WINDOW_ESTIMATE_HEIGHT);
  });
});
