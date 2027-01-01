// @vitest-environment node
import { describe, expect, it } from "vitest";
import {
  CoreTranscript,
  applyCorePatch,
  coreEventJson,
  coreRecordJson,
  entryRenderFields,
  sectionMemberOf,
  systemRenderFields,
} from "../src/lib/transcript-core-view.js";
import { Transcript } from "../wasm/transcript_core.js";

// The hub envelope's stamp: the session stream's own sequence and the upload's
// unix-second time.
function envelope(seq, seconds = 1_700_000_000 + seq) {
  return { seq, ts: seconds, stream_epoch: "e", session_id: "sess-a" };
}

function hubEvents() {
  return [
    { event: { kind: "turn_start" }, envelope: envelope(1) },
    {
      event: { kind: "reasoning_delta", text: "think" },
      envelope: envelope(2),
    },
    {
      event: { kind: "tool_start", id: "c1", name: "read", args: '{"path":"a"}' },
      envelope: envelope(3),
    },
    { event: { kind: "tool_output", id: "c1", chunk: "one " }, envelope: envelope(4) },
    { event: { kind: "tool_end", id: "c1", name: "read", result: "one two", ok: true }, envelope: envelope(5) },
    { event: { kind: "text_delta", text: "Hel" }, envelope: envelope(6) },
    { event: { kind: "text_delta", text: "lo" }, envelope: envelope(7) },
    { event: { kind: "notice", message: "heads up" }, envelope: envelope(8) },
    { event: { kind: "user_message", text: "typed" }, envelope: envelope(9) },
  ];
}

describe("hub events mapped onto the core's stamped Event", () => {
  it("carries the core's event body and the envelope's sequence and time", () => {
    expect(
      JSON.parse(
        coreEventJson(
          { kind: "tool_start", id: "c1", name: "shell", args: "{}" },
          envelope(7, 1_700_000_000),
        ),
      ),
    ).toEqual({
      seq: 7,
      at_ms: 1_700_000_000_000,
      body: { tool_start: { id: "c1", name: "shell", args: "{}" } },
    });
    expect(
      JSON.parse(coreEventJson({ kind: "user_message", text: "hi" }, envelope(1, 1_700_000_000))),
    ).toEqual({
      seq: 1,
      at_ms: 1_700_000_000_000,
      body: { steered: "hi" },
    });
    expect(
      JSON.parse(
        coreEventJson({ kind: "notice", message: "[error] boom" }, envelope(2)),
      ).body,
    ).toEqual({ notice: "[error] boom" });
  });

  it("stands each hub event for the durable record line the fold takes", () => {
    expect(
      JSON.parse(
        coreRecordJson({ kind: "text_delta", text: "hi" }, envelope(3, 10)),
      ),
    ).toEqual({ t: "text", chunk: "hi", seq: 3, at_ms: 10_000 });
    expect(
      JSON.parse(coreRecordJson({ kind: "notice", message: "n" }, envelope(4, 10))),
    ).toEqual({ t: "notice", msg: "n", seq: 4, at_ms: 10_000 });
    expect(
      JSON.parse(
        coreRecordJson({ kind: "user_message", text: "u" }, envelope(5, 10)),
      ),
    ).toEqual({ t: "steered", text: "u", seq: 5, at_ms: 10_000 });
    expect(
      JSON.parse(
        coreRecordJson(
          { kind: "tool_end", id: "c1", name: "read", result: "r", ok: true },
          envelope(6, 10),
        ),
      ),
    ).toEqual({
      t: "tool_end",
      id: "c1",
      name: "read",
      result: "r",
      ok: true,
      seq: 6,
      at_ms: 10_000,
    });
    expect(coreRecordJson({ kind: "turn_end" }, envelope(7))).toBeNull();
  });

  it("maps the hub's session events to nothing, since they are not records", () => {
    for (const kind of [
      "turn_start",
      "turn_end",
      "status_update",
      "ask_prompt",
      "usage",
    ]) {
      expect(coreEventJson({ kind }, envelope(1))).toBeNull();
    }
    expect(coreEventJson(null, envelope(1))).toBeNull();
  });

  it("gives an envelope without a usable stamp the zero stamp", () => {
    const parsed = JSON.parse(
      coreEventJson({ kind: "text_delta", text: "x" }, undefined),
    );
    expect(parsed.seq).toBe(0);
    expect(parsed.at_ms).toBe(0);
  });
});

describe("the PWA's transcript through the shared core", () => {
  it("folds a live stream and a batch of the same events into one view", () => {
    const live = new CoreTranscript(Transcript);
    const cached = { entries: [], sections: [] };
    try {
      for (const item of hubEvents()) {
        const patch = live.applyHubEvent(item.event, item.envelope);
        if (patch) {
          applyCorePatch(cached, patch);
        }
      }
      const folded = new CoreTranscript(Transcript).foldHubEvents(hubEvents());

      expect(cached.entries).toEqual(folded.entries);
      expect(cached.sections).toEqual(folded.sections);
      expect(folded.entries.map((entry) => entry.kind)).toEqual([
        "reasoning",
        "tool",
        "assistant",
        "system",
        "user",
      ]);
      expect(folded.entries[0].data).toEqual({ text: "think", took_ms: 1000 });
      expect(folded.entries[1].data.result).toBe("one two");
      expect(folded.entries[2].data).toBe("Hello");
      expect(folded.sections).toHaveLength(1);
      expect(folded.sections[0].members).toEqual([0, 1]);
      expect(folded.sections[0].summary_text).toBe(
        "Thought for 1s · Read 1 file",
      );
    } finally {
      live.free();
    }
  });

  it("returns no patch for a hub event that is not a transcript record", () => {
    const core = new CoreTranscript(Transcript);
    try {
      expect(core.applyHubEvent({ kind: "turn_start" }, envelope(1))).toBeNull();
      expect(core.applyHubEvent({ kind: "usage", prompt_tokens: 1 }, envelope(2))).toBeNull();
    } finally {
      core.free();
    }
  });

  it("maps a field of an unexpected shape to the core's string type", () => {
    const core = new CoreTranscript(Transcript);
    try {
      const patch = core.applyHubEvent(
        { kind: "text_delta", text: 5 },
        { seq: "not a number", ts: null },
      );
      expect(patch.entry_ops).toHaveLength(1);
      expect(patch.entry_ops[0].entry.data).toBe("5");
      expect(patch.entry_ops[0].entry.seq).toBe(0);
      expect(patch.entry_ops[0].entry.first_at_ms).toBe(0);
    } finally {
      core.free();
    }
  });

  it("starts a fresh state on reset", () => {
    const core = new CoreTranscript(Transcript);
    try {
      core.applyHubEvent({ kind: "text_delta", text: "old" }, envelope(1));
      core.reset();
      const patch = core.applyHubEvent(
        { kind: "text_delta", text: "new" },
        envelope(1),
      );
      expect(patch.entry_ops).toHaveLength(1);
      expect(patch.entry_ops[0].index).toBe(0);
      expect(patch.entry_ops[0].entry.data).toBe("new");
    } finally {
      core.free();
    }
  });
});

describe("the cached view's entry and section helpers", () => {
  it("finds the section listing an entry as a member", () => {
    const sections = [
      { head: 1, end: 4, members: [1, 3] },
      { head: 5, end: 6, members: [5] },
    ];
    expect(sectionMemberOf(sections, 1).head).toBe(1);
    expect(sectionMemberOf(sections, 3).head).toBe(1);
    expect(sectionMemberOf(sections, 2)).toBeNull();
    expect(sectionMemberOf(sections, 0)).toBeNull();
    expect(sectionMemberOf(sections, 5).head).toBe(5);
  });

  it("refuses a patch whose sections_from is out of range", () => {
    const view = { entries: [], sections: [{ head: 0, end: 1, members: [0] }] };
    const section = { head: 2, end: 3, members: [2], summary_text: "x" };
    expect(() =>
      applyCorePatch(view, { sections_from: 2, sections: [section] }),
    ).toThrow(/sections_from 2 is out of range for 1 cached sections/);
    // The refused patch left the cached sections as they were.
    expect(view.sections).toEqual([{ head: 0, end: 1, members: [0] }]);
    expect(() =>
      applyCorePatch(view, { sections_from: -1, sections: [] }),
    ).toThrow(/sections_from -1 is out of range/);
    expect(() => applyCorePatch(view, { sections: [] })).toThrow(
      /sections_from undefined is out of range/,
    );
    // A patch at the end of the cache is in range and appends its sections.
    applyCorePatch(view, { sections_from: 1, sections: [section] });
    expect(view.sections).toEqual([
      { head: 0, end: 1, members: [0] },
      section,
    ]);
  });

  it("gives each core entry the fields the components draw", () => {
    expect(entryRenderFields({ kind: "user", data: "hi" })).toEqual({
      type: "user",
      text: "hi",
    });
    expect(entryRenderFields({ kind: "assistant", data: "hello" })).toEqual({
      type: "assistant",
      text: "hello",
    });
    expect(
      entryRenderFields({
        kind: "reasoning",
        data: { text: "hmm", took_ms: 5 },
      }),
    ).toEqual({ type: "reasoning", text: "hmm" });
    expect(
      entryRenderFields({
        kind: "tool",
        data: {
          id: "c1",
          name: "read",
          args: "{}",
          result: "body",
          ok: true,
          done: true,
        },
      }),
    ).toEqual({
      type: "tool",
      name: "read",
      args: "{}",
      result: "body",
      status: "ok",
    });
    expect(
      entryRenderFields({
        kind: "tool",
        data: { name: "edit", args: "{}", result: "", ok: true, done: false },
      }).status,
    ).toBe("running");
    expect(
      entryRenderFields({
        kind: "tool",
        data: { name: "edit", args: "{}", result: "boom", ok: false, done: true },
      }).status,
    ).toBe("err");
    expect(entryRenderFields({ kind: "system", data: "a notice" })).toEqual({
      type: "notice",
      text: "a notice",
    });
  });

  it("draws a marked notice as the turn's error card", () => {
    expect(systemRenderFields("[error] boom")).toEqual({
      type: "error",
      text: "Turn error: boom",
      errorNotice: true,
    });
    expect(systemRenderFields("[error]no space")).toEqual({
      type: "error",
      text: "Turn error: no space",
      errorNotice: true,
    });
    expect(systemRenderFields("plain")).toEqual({
      type: "notice",
      text: "plain",
    });
    expect(systemRenderFields("[errors] not a marker")).toEqual({
      type: "notice",
      text: "[errors] not a marker",
    });
  });
});
