// The session's open ask queue: every question still waiting for an answer.
//
// The queue is session state, not transcript history — a queued question
// outlives the turn that asked it — so the node states the whole list on every
// `ask_queue` (`HubEvent::AskQueue`, `crates/hrdr-agent/src/hub/protocol.rs`)
// and an empty one drains what the last put up. The page reads which questions
// are open from that list alone: a run state cannot say, because it drops to
// `idle` when the asking turn ends while the question is still waiting.

/**
 * The open asks an `ask_queue` event states, in the order the questions
 * arrived, as the page's own fields. An entry with no request id draws nothing:
 * nothing could address it.
 */
export function openAsksFrom(ev) {
  const list = Array.isArray(ev?.asks) ? ev.asks : [];
  const asks = [];
  for (const entry of list) {
    if (!entry || typeof entry !== "object") {
      continue;
    }
    const requestId =
      typeof entry.request_id === "string" ? entry.request_id : "";
    if (!requestId) {
      continue;
    }
    asks.push({
      requestId,
      question: String(entry.question ?? ""),
      options: Array.isArray(entry.options)
        ? entry.options.filter((option) => typeof option === "string")
        : [],
    });
  }
  return asks;
}

/**
 * The header of the queue view: the TUI's own wording, which counts the open
 * questions only once a second one is waiting behind the front.
 */
export function askQueueHead(count) {
  return count > 1 ? "Question · " + count + " open" : "Question";
}
