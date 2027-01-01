// @vitest-environment node
import { describe, expect, it } from "vitest";
import {
  MAX_PENDING_CORE_EVENTS,
  createPendingCoreEvents,
} from "../src/lib/pending-core-events.js";

describe("transcript core events waiting for the core", () => {
  it("keeps them in order and hands them over once", () => {
    const pending = createPendingCoreEvents(3);
    for (const seq of [1, 2, 3]) {
      pending.push({ event: { kind: "notice", message: "m" + seq }, envelope: { seq } });
    }
    expect(pending.take().map((item) => item.envelope.seq)).toEqual([1, 2, 3]);
    // The queue is empty after taking, so a flush does not replay them.
    expect(pending.take()).toEqual([]);
  });

  it("drops the oldest events past its limit", () => {
    const pending = createPendingCoreEvents(3);
    for (const seq of [1, 2, 3, 4, 5]) {
      pending.push({ event: { kind: "notice", message: "m" + seq }, envelope: { seq } });
    }
    expect(pending.take().map((item) => item.envelope.seq)).toEqual([3, 4, 5]);
  });

  it("bounds the default queue at MAX_PENDING_CORE_EVENTS", () => {
    const pending = createPendingCoreEvents();
    const total = MAX_PENDING_CORE_EVENTS + 2;
    for (let seq = 1; seq <= total; seq += 1) {
      pending.push({ event: { kind: "notice", message: "m" + seq }, envelope: { seq } });
    }
    const taken = pending.take();
    expect(taken).toHaveLength(MAX_PENDING_CORE_EVENTS);
    expect(taken[0].envelope.seq).toBe(3);
    expect(taken[taken.length - 1].envelope.seq).toBe(total);
  });

  it("drops everything queued on clear", () => {
    const pending = createPendingCoreEvents();
    pending.push({ event: { kind: "notice", message: "old" }, envelope: { seq: 1 } });
    pending.clear();
    expect(pending.take()).toEqual([]);
  });
});
