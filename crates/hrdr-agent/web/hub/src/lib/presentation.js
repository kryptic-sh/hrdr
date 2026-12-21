// Pure presentation helpers for the hub PWA session list and header.

const SHELL_DESCRIPTION_MAX_CHARS = 60;
const INVISIBLE_RE =
  /[\u0000-\u001f\u007f-\u009f\u00ad\u061c\u180e\u200b-\u200f\u2028-\u202e\u2060-\u206f\u{1bca0}-\u{1bca3}\u{1d173}-\u{1d17a}\u{fff9}-\u{fffb}\u{e0000}-\u{e007f}\ufeff]/gu;

// The hub PWA cannot consume the Rust shared transcript model yet, so it reads
// the shell description from the raw tool args the way the shared model does:
// `sanitize_display_label` in `crates/hrdr-tools/src/lib.rs` — one line, no
// control or invisible/bidi characters, capped at `DISPLAY_LABEL_MAX_CHARS`.
// Keep this and that helper in sync: a change to the rules goes in both.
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
  const raw = parsed.description;
  if (typeof raw !== "string") {
    return "";
  }
  const firstLine = raw.split("\n")[0].replace(INVISIBLE_RE, "").trim();
  return Array.from(firstLine).slice(0, SHELL_DESCRIPTION_MAX_CHARS).join("");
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

export function groupSessions(sessions) {
  const groups = new Map();
  for (const sess of sessions || []) {
    const nodeKey = sess.node_fingerprint || "unknown";
    if (!groups.has(nodeKey)) {
      groups.set(nodeKey, []);
    }
    groups.get(nodeKey).push(sess);
  }
  return Array.from(groups.entries()).map(([key, list]) => ({
    key,
    label: machineGroupLabel(list[0], sessions),
    title: list[0].node_fingerprint || "",
    sessions: list,
  }));
}
