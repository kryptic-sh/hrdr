import { describe, expect, it, vi } from "vitest";
import {
  createHeldCorrection,
  createMicrotaskBatcher,
  correctionFor,
  heldCorrectionFor,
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

describe("createHeldCorrection", () => {
  it("holds the first layout it is given and hands it over once", () => {
    const correction = createHeldCorrection();
    const started = [72, 72];
    expect(correction.take()).toBeNull();
    correction.hold(started);
    // The next batch's layout is not the one the hold started from.
    correction.hold([72, 200]);
    expect(correction.take()).toBe(started);
    expect(correction.take()).toBeNull();
  });

  it("drops a held layout and holds the next one afresh", () => {
    const correction = createHeldCorrection();
    correction.hold([72, 72]);
    correction.drop();
    expect(correction.take()).toBeNull();
    const restarted = [72, 150];
    correction.hold(restarted);
    expect(correction.take()).toBe(restarted);
  });
});

describe("heldCorrectionFor", () => {
  const items = Array.from({ length: 6 }, (_, index) => ({
    id: "item-" + (index + 1),
  }));

  it("anchors on the entry at the top of the viewport now, not the held layout's", () => {
    // Held at the estimate; entries 1 and 2 measured 150 while the swipe ran,
    // and the reader stopped at 200. The layout as it stands has entry 2 at
    // the top edge (it spans 150..300), with entry 1 alone above it, so the
    // correction is entry 1's growth.
    const started = [72, 72, 72, 72, 72, 72];
    const settled = [150, 150, 72, 72, 72, 72];
    expect(heldCorrectionFor(started, settled, 200, items)).toEqual({
      delta: 78,
      itemId: "item-2",
      offset: -50,
    });
    // The held layout's entry at that position is entry 3, which is entries
    // away from the reader now and would move them by twice as much.
    expect(correctionFor(started, settled, 200, items)).toEqual({
      delta: 156,
      itemId: "item-3",
      offset: -56,
    });
  });

  it("reports nothing when only entries at or below the top edge grew", () => {
    const started = [72, 72, 72, 72, 72, 72];
    const settled = [72, 72, 300, 300, 72, 72];
    expect(heldCorrectionFor(started, settled, 144, items)).toBeNull();
  });

  it("counts an entry appended during the hold as height above the reader", () => {
    // Four entries held; the reader scrolled into the two that arrived since.
    const started = [72, 72, 72, 72];
    const settled = [72, 72, 72, 72, 72, 72];
    expect(heldCorrectionFor(started, settled, 400, items)).toEqual({
      delta: 72,
      itemId: "item-6",
      offset: -40,
    });
  });
});
