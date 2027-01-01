import { describe, expect, it } from "vitest";
import {
  queuedBadgeLabel,
  queuedFromUser,
  queuedPromptsFrom,
} from "../src/lib/queued-prompts.js";

describe("queued prompts", () => {
  it("words the badge from the origin the node sends", () => {
    // The origin names are `HubQueuedOrigin` in
    // `crates/hrdr-agent/src/hub/protocol.rs`; the Rust side pins the same words
    // in `queued_prompt_origins_serialize_as_the_page_expects`.
    expect(queuedBadgeLabel("user")).toBe("Queued");
    expect(queuedBadgeLabel("orchestrator")).toBe("Queued");
    expect(queuedBadgeLabel("system")).toBe("Queued");
    expect(queuedBadgeLabel("peer")).toBe("Queued peer");
    expect(queuedBadgeLabel("tool")).toBe("Queued tool result");
  });

  it("never draws an origin it does not know as the user's own", () => {
    expect(queuedBadgeLabel("something-new")).toBe("Queued");
    expect(queuedFromUser("something-new")).toBe(false);
    expect(queuedFromUser(undefined)).toBe(false);
  });

  it("only the user's own queued prompt is theirs", () => {
    expect(queuedFromUser("user")).toBe(true);
    for (const origin of ["orchestrator", "peer", "tool", "system"]) {
      expect(queuedFromUser(origin)).toBe(false);
    }
  });

  it("keeps the queue in order and drops what cannot be drawn", () => {
    expect(
      queuedPromptsFrom({
        kind: "status_update",
        queued: [
          { text: "typed mid-turn", origin: "user" },
          { text: "", origin: "user" },
          { origin: "peer" },
          null,
          "not an object",
          { text: "from a peer", origin: "peer" },
          { text: "a tool report", origin: "tool" },
        ],
      }),
    ).toEqual([
      { text: "typed mid-turn", badge: "Queued", user: true },
      { text: "from a peer", badge: "Queued peer", user: false },
      { text: "a tool report", badge: "Queued tool result", user: false },
    ]);
  });

  it("reads no queue from a status that has none", () => {
    expect(queuedPromptsFrom({ kind: "status_update", run_state: "idle" })).toEqual([]);
    expect(queuedPromptsFrom({ kind: "status_update", queued: "nope" })).toEqual([]);
    expect(queuedPromptsFrom(null)).toEqual([]);
  });
});
