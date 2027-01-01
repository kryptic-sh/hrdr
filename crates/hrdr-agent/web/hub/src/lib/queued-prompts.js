// A prompt queued behind the session's running turn: drawn under the
// transcript before its turn starts, the way the TUI draws its pending block
// (`queued_chunks` and `materialize_transcript` in
// `crates/hrdr-tui/src/ui/assembly.rs`), and gone once
// the turn drains it.
//
// The queue is session state, not transcript history. The node reports the
// whole list on every `status_update` (`HubEvent::StatusUpdate.queued`,
// `crates/hrdr-agent/src/hub/protocol.rs`) and a status without one drains what
// the last one put up, so the page never has to guess which prompt a later turn
// opened.

/**
 * The badge a queued prompt wears, worded from the origin the node reports
 * (`HubQueuedOrigin` in `crates/hrdr-agent/src/hub/protocol.rs`, whose serde
 * names `web/hub/tests/queued-prompts.test.js` pins). The TUI badges the same
 * way: a peer's message or a tool's report says where it came from and never
 * wears the user's own prompt look.
 */
export function queuedBadgeLabel(origin) {
  switch (origin) {
    case "peer":
      return "Queued peer";
    case "tool":
      return "Queued tool result";
    default:
      // `user`, `orchestrator`, `system`, and any origin a newer node names:
      // plain "Queued", and never the user's own.
      return "Queued";
  }
}

/** Whether a queued prompt is the user's own, drawn as their prompt. */
export function queuedFromUser(origin) {
  return origin === "user";
}

/**
 * The queued prompts a `status_update` reports, in the order they will run, as
 * the page's own item fields. An entry with no text, or a status with no queue,
 * draws nothing.
 */
export function queuedPromptsFrom(ev) {
  const list = Array.isArray(ev?.queued) ? ev.queued : [];
  const prompts = [];
  for (const entry of list) {
    if (!entry || typeof entry !== "object") {
      continue;
    }
    const text = String(entry.text ?? "");
    if (!text) {
      continue;
    }
    prompts.push({
      text,
      badge: queuedBadgeLabel(entry.origin),
      user: queuedFromUser(entry.origin),
    });
  }
  return prompts;
}
