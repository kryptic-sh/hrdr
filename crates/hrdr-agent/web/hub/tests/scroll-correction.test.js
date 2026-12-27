import { describe, expect, it, vi } from "vitest";
import {
  createDeferredCorrection,
  createMicrotaskBatcher,
  correctionFor,
} from "../src/lib/scroll-correction.js";

describe("correctionFor", () => {
  const items = Array.from({ length: 4 }, (_, index) => ({ id: "item-" + (index + 1) }));

  it("keeps the first visible entry in place when entries above it grow", () => {
    // The reader is 50px into entry 2 (offsets 0, 100, 300, 400).
    const before = [100, 200, 100, 100];
    const after = [160, 200, 100, 100];
    const correction = correctionFor(before, after, 150, items);
    expect(correction).toEqual({ delta: 60, itemId: "item-2", offset: -50 });
  });

  it("moves the scroll position by the negative change above the reader", () => {
    const before = [100, 200, 100, 100];
    const after = [40, 200, 100, 100];
    const correction = correctionFor(before, after, 150, items);
    expect(correction).toEqual({ delta: -60, itemId: "item-2", offset: -50 });
  });

  it("ignores changes below the first visible entry", () => {
    const before = [100, 200, 100, 100];
    const after = [100, 200, 500, 100];
    expect(correctionFor(before, after, 150, items)).toBeNull();
  });

  it("ignores a sub-half-pixel drift", () => {
    const before = [100, 200, 100, 100];
    const after = [100.4, 200, 100, 100];
    expect(correctionFor(before, after, 150, items)).toBeNull();
  });

  it("returns null when the anchor fell out of the transcript", () => {
    const before = [100, 200, 100, 100];
    const after = [160, 200, 100, 100];
    expect(correctionFor(before, after, 150, items.slice(0, 1))).toBeNull();
  });
});

describe("createMicrotaskBatcher", () => {
  it("flushes a burst of schedules once", async () => {
    const flush = vi.fn();
    const batcher = createMicrotaskBatcher(flush);
    expect(batcher.isPending()).toBe(false);
    batcher.schedule();
    batcher.schedule();
    batcher.schedule();
    expect(batcher.isPending()).toBe(true);
    expect(flush).not.toHaveBeenCalled();
    await Promise.resolve();
    expect(flush).toHaveBeenCalledTimes(1);
    expect(batcher.isPending()).toBe(false);
    // A later batch schedules and flushes again.
    batcher.schedule();
    await Promise.resolve();
    expect(flush).toHaveBeenCalledTimes(2);
  });

  it("cancel drops a flush that has not run yet", async () => {
    const flush = vi.fn();
    const batcher = createMicrotaskBatcher(flush);
    batcher.schedule();
    batcher.cancel();
    expect(batcher.isPending()).toBe(false);
    await Promise.resolve();
    expect(flush).not.toHaveBeenCalled();
    // After a cancel the batcher schedules a fresh batch.
    batcher.schedule();
    await Promise.resolve();
    expect(flush).toHaveBeenCalledTimes(1);
  });

  it("corrects one burst of measurements once, not once per row", async () => {
    // One ResizeObserver delivery measures three rows that each grew above the
    // reader; the batcher turns the whole delivery into one correction.
    const flush = vi.fn();
    const batcher = createMicrotaskBatcher(flush);
    for (let row = 0; row < 3; row += 1) {
      batcher.schedule();
    }
    await Promise.resolve();
    expect(flush).toHaveBeenCalledTimes(1);
  });
});

describe("createDeferredCorrection", () => {
  it("accumulates deltas and hands them over once", () => {
    const correction = createDeferredCorrection();
    expect(correction.pending()).toBe(0);
    correction.add(60);
    correction.add(-40);
    expect(correction.pending()).toBe(20);
    expect(correction.take()).toBe(20);
    expect(correction.take()).toBe(0);
    correction.add(30);
    correction.drop();
    expect(correction.take()).toBe(0);
  });
});
