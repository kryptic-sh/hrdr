import { describe, expect, it } from "vitest";

import { askQueueHead, openAsksFrom } from "../src/lib/ask-queue.js";

describe("the open ask queue the page reads", () => {
  it("reads the entries an ask_queue event states, in the order they arrived", () => {
    // The field names are the node's (`HubOpenAsk` in
    // `crates/hrdr-agent/src/hub/protocol.rs`, pinned with the same names by
    // `an_ask_queue_states_the_whole_queue_and_an_empty_one_drains_it`).
    expect(
      openAsksFrom({
        kind: "ask_queue",
        asks: [
          { request_id: "ask-1", question: "First?", options: ["A", "B"] },
          { request_id: "ask-2", question: "Second?", options: [] },
        ],
      }),
    ).toEqual([
      { requestId: "ask-1", question: "First?", options: ["A", "B"] },
      { requestId: "ask-2", question: "Second?", options: [] },
    ]);
  });

  it("draws nothing for an empty queue, a missing list or a broken entry", () => {
    expect(openAsksFrom({ kind: "ask_queue", asks: [] })).toEqual([]);
    expect(openAsksFrom({ kind: "ask_queue" })).toEqual([]);
    expect(openAsksFrom(null)).toEqual([]);
    for (const entry of [
      null,
      "ask-1",
      {},
      { request_id: "" },
      { request_id: 7, question: "q" },
    ]) {
      expect(
        openAsksFrom({ kind: "ask_queue", asks: [entry] }),
        JSON.stringify(entry),
      ).toEqual([]);
    }
    expect(
      openAsksFrom({
        kind: "ask_queue",
        asks: [{ request_id: "ask-1", options: [1, null, "Yes"] }],
      }),
    ).toEqual([{ requestId: "ask-1", question: "", options: ["Yes"] }]);
  });

  it("counts the open questions once a second one is waiting", () => {
    // The TUI's own wording (`crates/hrdr-tui/src/ui/modals.rs`).
    expect(askQueueHead(1)).toBe("Question");
    expect(askQueueHead(2)).toBe("Question · 2 open");
    expect(askQueueHead(5)).toBe("Question · 5 open");
  });
});
