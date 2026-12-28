// Pure presentation helpers for the hub PWA session list and header.

import { isWaitingForAnswer } from "./stream-core.js";

const DISPLAY_LABEL_MAX_CHARS = 60;
const INVISIBLE_RE =
  /[\u0000-\u001f\u007f-\u009f\u00ad\u061c\u180e\u200b-\u200f\u2028-\u202e\u2060-\u206f\u{1bca0}-\u{1bca3}\u{1d173}-\u{1d17a}\u{fff9}-\u{fffb}\u{e0000}-\u{e007f}\ufeff]/gu;

// The hub PWA cannot consume the Rust shared transcript model yet, so it reads
// display labels from raw tool args the way the shared model does:
// `sanitize_display_label` in `crates/hrdr-tools/src/lib.rs` — one line, no
// control or invisible/bidi characters, capped at `DISPLAY_LABEL_MAX_CHARS`.
// Keep this and that helper in sync: a change to the rules goes in both.
export function sanitizeDisplayLabel(raw) {
  if (typeof raw !== "string") {
    return "";
  }
  const firstLine = raw.split("\n")[0].replace(INVISIBLE_RE, "").trim();
  return Array.from(firstLine).slice(0, DISPLAY_LABEL_MAX_CHARS).join("");
}

export function shellDescription(args) {
  let parsed;
  try {
    parsed = JSON.parse(String(args || ""));
  } catch {
    return "";
  }
  if (!parsed || typeof parsed !== "object") {
    return "";
  }
  return sanitizeDisplayLabel(parsed.description);
}

export function shortNodeFingerprint(nodeFingerprint) {
  const raw = String(nodeFingerprint || "").replace(/^sha256:/i, "");
  return raw.slice(0, 16) || "unknown";
}

export function machineGroupLabel(sess, allSessions) {
  const label = sess.machine || "unknown";
  const nodeKey = sess.node_fingerprint || "unknown";
  const shared = (allSessions || []).some(
    (other) =>
      (other.node_fingerprint || "unknown") !== nodeKey &&
      (other.machine || "unknown") === label,
  );
  return shared ? label + " (" + shortNodeFingerprint(nodeKey) + ")" : label;
}

export function formatModel(sess) {
  if (sess.provider && sess.model) {
    return sess.provider + "://" + sess.model;
  }
  return sess.model || sess.provider || "unknown model";
}

// A row's second line. A row in the waiting block also names its machine.
export function sessionMeta(sess, allSessions, group) {
  const model = formatModel(sess);
  return group.showMachineLabel
    ? model + " · " + machineGroupLabel(sess, allSessions)
    : model;
}

export function statusClass(runState) {
  switch (runState) {
    case "idle":
    case "running":
    case "waiting_ask":
    case "offline":
      return "status-" + runState;
    default:
      return "status-offline";
  }
}

// Order a refreshed list against the one the page is already showing: sessions
// it knows keep their places, new ones arrive at the end in the order the
// server sent them. The server sorts by last-seen, which moves with every
// event, so without this a refresh alone would reorder the sidebar.
export function mergeSessionOrder(previous, incoming) {
  const list = Array.isArray(incoming) ? incoming : [];
  const byId = new Map();
  for (const sess of list) {
    if (sess && sess.hub_session_id) {
      byId.set(sess.hub_session_id, sess);
    }
  }
  const ordered = [];
  const seen = new Set();
  for (const sess of Array.isArray(previous) ? previous : []) {
    const id = sess && sess.hub_session_id;
    if (id && byId.has(id) && !seen.has(id)) {
      ordered.push(byId.get(id));
      seen.add(id);
    }
  }
  for (const sess of list) {
    const id = sess && sess.hub_session_id;
    if (!id || !seen.has(id)) {
      ordered.push(sess);
      if (id) {
        seen.add(id);
      }
    }
  }
  return ordered;
}

// The sessions with an open question the page can answer, in the order they
// already have.
function waitingSessions(list) {
  return list.filter((sess) => isWaitingForAnswer(sess));
}

function distinctMachineCount(list) {
  return new Set(list.map((sess) => sess.node_fingerprint || "unknown")).size;
}

// One block for everyone who waits, first, then the machine groups as they
// were: every non-waiting session under its own machine in first-seen order.
// An empty group is never returned. Keys are stable — "waiting" for the one
// block, the machine's fingerprint for the others — so a state change moves
// only the row that changed and never re-keys its neighbours.
//
// The waiting block's header names no machine, so its rows carry their own
// machine label once the page shows more than one machine at all
// (`showMachineLabel`).
export function groupSessions(sessions) {
  const list = Array.isArray(sessions) ? sessions : [];
  const waiting = waitingSessions(list);
  const groups = [];
  if (waiting.length > 0) {
    groups.push({
      key: "waiting",
      label: "Waiting for you",
      title: "",
      sessions: waiting,
      showMachineLabel: distinctMachineCount(list) > 1,
    });
  }
  // The machines keep the order of the whole list, so that a session starting
  // to wait does not swap the blocks below.
  const byMachine = new Map();
  for (const sess of list) {
    const nodeKey = sess.node_fingerprint || "unknown";
    if (!byMachine.has(nodeKey)) {
      byMachine.set(nodeKey, []);
    }
    if (!isWaitingForAnswer(sess)) {
      byMachine.get(nodeKey).push(sess);
    }
  }
  for (const [nodeKey, machineSessions] of byMachine) {
    if (machineSessions.length === 0) {
      continue;
    }
    groups.push({
      key: nodeKey,
      label: machineGroupLabel(machineSessions[0], list),
      title: machineSessions[0].node_fingerprint || "",
      sessions: machineSessions,
    });
  }
  return groups;
}

export function waitingSessionCount(sessions) {
  return waitingSessions(Array.isArray(sessions) ? sessions : []).length;
}

// The badge's screen-reader sentence; "" hides the badge's announcement.
export function waitingAnnouncement(count) {
  if (!Number.isInteger(count) || count < 1) {
    return "";
  }
  return count === 1
    ? "1 session waits for an answer"
    : count + " sessions wait for an answer";
}

// The tab title carries how many sessions wait: "(2) hrdr hub"; zero shows the
// plain title. The base is captured once from the document, so the page never
// grows nested prefixes.
let baseTitle = null;

export function applyWaitingTitle(count) {
  if (baseTitle === null) {
    baseTitle = (typeof document !== "undefined" ? document.title : "") || "hrdr hub";
  }
  if (typeof document !== "undefined") {
    document.title =
      Number.isInteger(count) && count > 0 ? "(" + count + ") " + baseTitle : baseTitle;
  }
}
