import { describe, expect, it } from "vitest";
import {
  applyWaitingTitle,
  groupSessions,
  isChildSession,
  mergeSessionOrder,
  sessionChildren,
  sessionLabel,
  subagentTabs,
  waitingAnnouncement,
  waitingSessionCount,
} from "../src/lib/presentation.js";

const FP_A = "sha256:" + "a".repeat(64);
const FP_B = "sha256:" + "b".repeat(64);

function sess(id, node, runState, connected = true, parent = null) {
  return {
    hub_session_id: id,
    session_id: id,
    session_name: id,
    machine: "machine-" + node,
    node_fingerprint: "sha256:" + node.repeat(64),
    connected,
    run_state: runState,
    provider: "provider",
    model: "model",
    cwd: "/tmp",
    ...(parent ? { parent_hub_session_id: parent } : {}),
  };
}

function flattened(groups) {
  return groups.flatMap((group) => group.sessions.map((s) => s.hub_session_id));
}

describe("session list presentation", () => {
  it("puts every waiting session in one first block, the machines below", () => {
    const list = [
      sess("a", "a", "idle"),
      sess("b", "b", "waiting_ask"),
      sess("c", "a", "waiting_ask"),
      sess("d", "a", "offline", false),
    ];
    const groups = groupSessions(list);
    expect(groups[0].key).toBe("waiting");
    expect(groups[0].label).toBe("Waiting for you");
    expect(groups[0].sessions.map((s) => s.hub_session_id)).toEqual(["b", "c"]);
    // The machine groups below hold only the rest, in first-seen machine
    // order, and the flattened result is the waiting block first.
    expect(groups.slice(1).map((g) => g.key)).toEqual([FP_A]);
    expect(flattened(groups)).toEqual(["b", "c", "a", "d"]);
    // Two machines on the page: the waiting block's rows carry their own
    // machine label, since its header names none.
    expect(groups[0].showMachineLabel).toBe(true);
  });

  it("does not promote a waiting session the page cannot talk to", () => {
    const list = [
      sess("live", "a", "idle"),
      sess("gone", "a", "waiting_ask", false),
      sess("offline-state", "a", "offline"),
      sess("child", "a", "waiting_ask", true, "hs_parent"),
    ];
    // Nothing here is waiting *and* answerable, so nothing moves: neither the
    // disconnected question, the offline state nor a child's question — the
    // page can only view a child — jumps to the top.
    const groups = groupSessions(list);
    expect(groups.some((g) => g.key === "waiting")).toBe(false);
    expect(flattened(groups)).toEqual(["live", "gone", "offline-state", "child"]);
  });

  it("splits a machine's waiting sessions from its resting ones", () => {
    const groups = groupSessions([
      sess("a1", "a", "idle"),
      sess("a2", "a", "waiting_ask"),
    ]);
    expect(groups.map((g) => g.key)).toEqual(["waiting", FP_A]);
    expect(groups[0].sessions.map((s) => s.hub_session_id)).toEqual(["a2"]);
    expect(groups[1].sessions.map((s) => s.hub_session_id)).toEqual(["a1"]);
    // One machine on the page: a label on every row would say nothing.
    expect(groups[0].showMachineLabel).toBe(false);
  });

  it("shows no waiting block when nothing waits", () => {
    const groups = groupSessions([
      sess("a1", "a", "idle"),
      sess("b1", "b", "running"),
    ]);
    expect(groups.map((g) => g.key)).toEqual([FP_A, FP_B]);
    expect(groups.some((g) => g.label === "Waiting for you")).toBe(false);
  });

  it("keys the blocks by name, never by place", () => {
    const groups = groupSessions([
      sess("a1", "a", "waiting_ask"),
      sess("b1", "b", "waiting_ask"),
      sess("a2", "a", "idle"),
      sess("b2", "b", "idle"),
    ]);
    expect(groups.map((g) => g.key)).toEqual(["waiting", FP_A, FP_B]);
    expect(new Set(groups.map((g) => g.key)).size).toBe(groups.length);
  });

  it("keeps the machines' order when the first machine's session waits", () => {
    const list = (first) => [
      sess("a1", "a", first),
      sess("b1", "b", "idle"),
      sess("a2", "a", "idle"),
    ];
    expect(groupSessions(list("idle")).map((g) => g.key)).toEqual([FP_A, FP_B]);
    expect(groupSessions(list("waiting_ask")).map((g) => g.key)).toEqual([
      "waiting",
      FP_A,
      FP_B,
    ]);
    // A machine whose sessions all wait has no block of its own.
    expect(
      groupSessions([sess("a1", "a", "waiting_ask"), sess("b1", "b", "idle")]).map(
        (g) => g.key,
      ),
    ).toEqual(["waiting", FP_B]);
  });

  it("keeps a machine's key across a state change", () => {
    const before = groupSessions([
      sess("a1", "a", "idle"),
      sess("a2", "a", "running"),
      sess("b1", "b", "waiting_ask"),
    ]);
    const after = groupSessions([
      sess("a1", "a", "idle"),
      sess("a2", "a", "running"),
      sess("b1", "b", "idle"),
    ]);
    expect(before.map((g) => g.key)).toEqual(["waiting", FP_A]);
    // b1's question ended, so its machine's block appears — machine A keeps
    // the key it had; no block is re-keyed by where it now sits.
    expect(after.map((g) => g.key)).toEqual([FP_A, FP_B]);
  });

  it("keeps the shown order across a reshuffled refresh", () => {
    const previous = [sess("a", "a", "idle"), sess("b", "b", "idle")];
    // The server sorts by last-seen, which moves with every event: same
    // sessions, new order, new objects.
    const reshuffled = [sess("b", "b", "idle"), sess("a", "a", "idle")];
    expect(
      mergeSessionOrder(previous, reshuffled).map((s) => s.hub_session_id),
    ).toEqual(["a", "b"]);
    // A new session arrives at the end, a gone one drops out.
    const withNew = [sess("c", "c", "idle"), reshuffled[0], reshuffled[1]];
    expect(
      mergeSessionOrder(previous, withNew).map((s) => s.hub_session_id),
    ).toEqual(["a", "b", "c"]);
    expect(
      mergeSessionOrder(previous, [reshuffled[0]]).map((s) => s.hub_session_id),
    ).toEqual(["b"]);
  });

  it("counts only waiting sessions the page can talk to", () => {
    const list = [
      sess("a", "a", "waiting_ask"),
      sess("b", "b", "waiting_ask"),
      sess("c", "c", "waiting_ask", false),
      sess("d", "d", "idle"),
      sess("child", "a", "waiting_ask", true, "hs_parent"),
    ];
    expect(waitingSessionCount(list)).toBe(2);
    expect(waitingSessionCount([])).toBe(0);
    expect(waitingSessionCount(undefined)).toBe(0);
  });

  it("spells the badge's screen-reader sentence", () => {
    expect(waitingAnnouncement(0)).toBe("");
    expect(waitingAnnouncement(-1)).toBe("");
    expect(waitingAnnouncement(1.5)).toBe("");
    expect(waitingAnnouncement(1)).toBe("1 session waits for an answer");
    expect(waitingAnnouncement(2)).toBe("2 sessions wait for an answer");
  });

  it("carries the waiting count at the front of the tab title", () => {
    document.title = "hrdr hub";
    applyWaitingTitle(2);
    expect(document.title).toBe("(2) hrdr hub");
    applyWaitingTitle(1);
    expect(document.title).toBe("(1) hrdr hub");
    applyWaitingTitle(0);
    expect(document.title).toBe("hrdr hub");
    // A later mount finds its base without stacking a prefix.
    applyWaitingTitle(3);
    expect(document.title).toBe("(3) hrdr hub");
    applyWaitingTitle(0);
    expect(document.title).toBe("hrdr hub");
  });

  it("nests a child session under its parent and keeps an orphan one as a row", () => {
    const list = [
      sess("hs_a", "a", "idle"),
      sess("hc_child", "a", "running", true, "hs_a"),
      sess("hs_b", "a", "idle"),
    ];
    const groups = groupSessions(list);
    expect(groups.map((g) => g.key)).toEqual([FP_A]);
    // The child is not a row of its own: the sidebar draws it under hs_a.
    expect(flattened(groups)).toEqual(["hs_a", "hs_b"]);
    expect(
      sessionChildren(list, "hs_a").map((s) => s.hub_session_id),
    ).toEqual(["hc_child"]);
    expect(sessionChildren(list, "hs_other")).toEqual([]);
    // A child whose parent is not in the list keeps a row, so a stale list
    // never makes one disappear.
    const orphan = sess("hc_orphan", "a", "finished", true, "hs_gone");
    expect(flattened(groupSessions([orphan]))).toEqual(["hc_orphan"]);
  });

  it("names a child by its own label, not the parent's inherited name", () => {
    const parent = sess("hs_a", "a", "idle");
    const child = {
      ...sess("hc_child", "a", "finished", true, "hs_a"),
      child_label: "sub-agent: edit",
    };
    expect(isChildSession(parent)).toBe(false);
    expect(isChildSession(child)).toBe(true);
    expect(isChildSession(null)).toBe(false);
    expect(sessionLabel(parent)).toBe("hs_a");
    expect(sessionLabel(child)).toBe("sub-agent: edit");
    // A child the hub sent without a label falls back to its own id.
    expect(sessionLabel({ ...child, child_label: undefined })).toBe("hc_child");
    expect(sessionLabel(null)).toBe("");
  });

  it("offers the parent and its children as one selector", () => {
    const parent = sess("hs_a", "a", "idle");
    const one = {
      ...sess("hc_1", "a", "running", true, "hs_a"),
      child_label: "sub-agent: one",
    };
    const two = {
      ...sess("hc_2", "a", "finished", true, "hs_a"),
      child_label: "sub-agent: two",
    };
    const list = [parent, one, two];
    const fromParent = subagentTabs(parent, list);
    expect(fromParent.main.hub_session_id).toBe("hs_a");
    expect(fromParent.children.map((s) => s.hub_session_id)).toEqual([
      "hc_1",
      "hc_2",
    ]);
    // A child in view keeps its parent as the main tab, with its own status.
    const fromChild = subagentTabs(one, list);
    expect(fromChild.main.hub_session_id).toBe("hs_a");
    expect(fromChild.children.map((s) => s.run_state)).toEqual([
      "running",
      "finished",
    ]);
    // No children: no selector at all.
    expect(subagentTabs(parent, [parent])).toBeNull();
    expect(subagentTabs(null, list)).toBeNull();
    // A child whose parent is gone has no main transcript to offer.
    expect(subagentTabs(one, [one])).toBeNull();
  });
});
