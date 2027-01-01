// @vitest-environment node
import { describe, expect, it } from "vitest";
import { CoreTranscript } from "../src/lib/transcript-core-view.js";
import { createTranscriptItems } from "../src/lib/transcript-items.js";
import { Transcript } from "../wasm/transcript_core.js";

// The page's side of `createTranscriptItems`: a plain item list, the entry and
// section maps, and an id lookup that counts its calls, the way App.svelte
// scans `transcriptItems` for an item id. No Svelte, no windowing.
function pageHarness() {
  const items = [];
  const entryItems = new Map();
  const sectionItems = new Map();
  const coreView = { entries: [], sections: [] };
  const lookups = { calls: 0 };
  let itemCounter = 0;

  function findItem(itemId) {
    if (!itemId) {
      return null;
    }
    lookups.calls += 1;
    for (let index = items.length - 1; index >= 0; index -= 1) {
      const item = items[index];
      if (item.id === itemId) {
        return item;
      }
      if (item.type === "activity") {
        const member = item.members.find((candidate) => candidate.id === itemId);
        if (member) {
          return member;
        }
      }
    }
    return null;
  }
  function nextItemId() {
    return "item-" + ++itemCounter;
  }
  function addItem(fields) {
    const item = { id: nextItemId(), ...fields };
    items.push(item);
    return item;
  }
  function dropItem(item) {
    const at = items.findIndex((candidate) => candidate.id === item.id);
    if (at !== -1) {
      items.splice(at, 1);
    }
  }
  function addUserEntryItem(index, text) {
    const item = addItem({ type: "user", text, entryIndex: index });
    entryItems.set(index, { itemId: item.id, sectionHead: null });
  }
  const coreItems = createTranscriptItems({
    addItem,
    dropItem,
    nextItemId,
    coreView,
    entryItems,
    sectionItems,
    findItem,
    addUserEntryItem,
    onTurnError: () => {},
    onStreaming: () => {},
  });
  return { items, coreView, coreItems, lookups };
}

// One cycle is a bounded run of thinking and a tool call (one activity section)
// broken by an assistant reply, folded by the shared core.
function cycleEvents(cycle) {
  return [
    { kind: "reasoning_delta", text: "think" },
    { kind: "tool_start", id: "c" + cycle, name: "read", args: "{}" },
    { kind: "tool_end", id: "c" + cycle, name: "read", result: "ok", ok: true },
    { kind: "text_delta", text: "reply " + cycle },
  ];
}

function tailPatchLookups(cycles) {
  const core = new CoreTranscript(Transcript);
  const harness = pageHarness();
  let seq = 0;
  let lookups = 0;
  try {
    for (let cycle = 0; cycle < cycles; cycle += 1) {
      for (const event of cycleEvents(cycle)) {
        seq += 1;
        const patch = core.applyHubEvent(event, { seq, ts: 1_700_000_000 + seq });
        const before = harness.lookups.calls;
        harness.coreItems.apply(patch);
        lookups = harness.lookups.calls - before;
      }
    }
  } finally {
    core.free();
  }
  return { lookups, sections: harness.coreView.sections.length };
}

describe("the page's items over the core's patches", () => {
  it("resolves only the tail's items on a live patch, whatever the transcript's length", () => {
    const short = tailPatchLookups(4);
    const long = tailPatchLookups(40);
    expect(long.sections).toBe(40);
    expect(short.lookups).toBeGreaterThan(0);
    // A tail patch touches the last section and its members: what it resolves
    // does not grow with the sections cached ahead of it.
    expect(long.lookups).toBe(short.lookups);
  });

  it("creates an activity section collapsed, as the TUI's section starts", () => {
    const core = new CoreTranscript(Transcript);
    const harness = pageHarness();
    let seq = 0;
    try {
      for (const event of cycleEvents(0)) {
        seq += 1;
        const patch = core.applyHubEvent(event, { seq, ts: 1_700_000_000 + seq });
        if (patch) {
          harness.coreItems.apply(patch);
        }
      }
    } finally {
      core.free();
    }
    const sections = harness.items.filter((item) => item.type === "activity");
    expect(sections).toHaveLength(1);
    expect(sections[0].listed).toBe(false);
  });

  it("lands on the same items whether a patch syncs the tail or every section", () => {
    const events = [...cycleEvents(0), ...cycleEvents(1), ...lateSettleEvents()];
    const { partial, staleAt } = runStream(events);
    // The late settle replaces the section list from the first section on, so
    // the tail-only sync has to reach past the last section to be sound.
    expect(partial.coreView.sections.length).toBeGreaterThan(1);
    expect(staleAt).toEqual([]);
    // A patch's partial sync is only sound if it lands where a full sweep of
    // every cached section does.
    expect(partial.items.map(stripIds)).toEqual(
      fullySynced(partial.items, partial.coreView.sections),
    );
  });
});

// A tool call left open while a reply and another call stream past it, then
// settled late: the core's patch for that settle replaces the section list from
// that first section on, so more than the last section's summary changed.
function lateSettleEvents() {
  return [
    { kind: "tool_start", id: "late", name: "read", args: "{}" },
    { kind: "text_delta", text: "first" },
    { kind: "reasoning_delta", text: "think" },
    { kind: "tool_start", id: "now", name: "read", args: "{}" },
    { kind: "tool_end", id: "now", name: "read", result: "ok", ok: true },
    { kind: "text_delta", text: "second" },
    { kind: "tool_end", id: "late", name: "read", result: "ok", ok: true },
  ];
}

// One item without its minted id (each run mints its own), nested members too.
function stripIds(item) {
  const copy = { ...item };
  delete copy.id;
  if (Array.isArray(copy.members)) {
    copy.members = copy.members.map(stripIds);
  }
  return copy;
}

// What a sweep of every cached section would leave: the page's items with each
// section item's summary taken from the core's own section, ids stripped.
function fullySynced(items, sections) {
  const byHead = new Map(sections.map((section) => [section.head, section]));
  return items.map((item) => {
    const copy = stripIds(item);
    if (copy.type === "activity") {
      const section = byHead.get(copy.sectionHead);
      copy.summary = section.summary;
      copy.summaryText = section.summary_text;
    }
    return copy;
  });
}

// The stream through the page, collecting at each patch any section item that
// does not carry the core's own summary for its section.
function runStream(events) {
  const core = new CoreTranscript(Transcript);
  const harness = pageHarness();
  const staleAt = [];
  let seq = 0;
  try {
    for (const event of events) {
      seq += 1;
      const patch = core.applyHubEvent(event, { seq, ts: 1_700_000_000 + seq });
      if (!patch) {
        continue;
      }
      harness.coreItems.apply(patch);
      const expected = fullySynced(harness.items, harness.coreView.sections);
      const actual = harness.items.map(stripIds);
      for (const [at, item] of actual.entries()) {
        if (JSON.stringify(item) !== JSON.stringify(expected[at])) {
          staleAt.push({ event: event.kind, index: at, item, expected: expected[at] });
        }
      }
    }
  } finally {
    core.free();
  }
  return { partial: harness, staleAt };
}
