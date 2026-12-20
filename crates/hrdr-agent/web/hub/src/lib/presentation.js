// Pure presentation helpers for the hub PWA session list and header.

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
