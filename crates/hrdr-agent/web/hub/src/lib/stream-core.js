// Pure PWA stream/auth/selection logic shared by the Svelte app and tests.

export const STREAM_RETRY_INITIAL_MS = 1000;
export const STREAM_RETRY_MAX_MS = 30000;
export const STREAM_STABLE_LIVE_MS = 5000;
const STREAM_CURSOR_RE = /^([0-9a-f]{32}):([1-9][0-9]*)$/;

export function computeRetryDelay(attempt) {
  const exponent = Math.min(Math.max(attempt || 0, 0), 5);
  return Math.min(
    STREAM_RETRY_MAX_MS,
    STREAM_RETRY_INITIAL_MS * Math.pow(2, exponent),
  );
}

export function nextRetryState(attempt, stable) {
  const effective = stable ? 0 : Math.max(attempt || 0, 0);
  return {
    delay_ms: computeRetryDelay(effective),
    next_attempt: effective + 1,
  };
}

// How the detail of a status begins when a failed turn waits for its next try;
// HUB_FAILED_TURN_NOTE_PREFIX in src/hub/protocol.rs. A stopgap until a protocol
// version has a field for it. A session says it only while idle, and the page shows
// it only then (`waitingTurn` in App.svelte).
export const FAILED_TURN_NOTE_PREFIX = "failed turn:";

export function failedTurnNote(ev) {
  const detail = ev && ev.kind === "status_update" ? ev.detail : null;
  return typeof detail === "string" && detail.startsWith(FAILED_TURN_NOTE_PREFIX)
    ? detail
    : "";
}

export function parseStreamCursor(id) {
  if (typeof id !== "string") {
    return null;
  }
  const match = STREAM_CURSOR_RE.exec(id);
  if (!match) {
    return null;
  }
  const seq = Number(match[2]);
  if (!Number.isSafeInteger(seq) || seq < 1) {
    return null;
  }
  return { stream_epoch: match[1], seq };
}

export function buildStreamHeaders(baseHeaders, lastEventId) {
  const headers = Object.assign({}, baseHeaders || {});
  if (parseStreamCursor(lastEventId)) {
    headers["Last-Event-ID"] = lastEventId;
  }
  return headers;
}

export function parseAuthMode(raw) {
  if (typeof raw !== "string") {
    return null;
  }
  let data;
  try {
    data = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!data || typeof data !== "object" || Array.isArray(data)) {
    return null;
  }
  if (data.mode === "bearer" || data.mode === "tailscale") {
    return data.mode;
  }
  return null;
}

export function authUiState(mode, hasToken) {
  if (mode === "tailscale") {
    return {
      kind: "tailscale",
      tokenForm: false,
      signout: false,
      retry: true,
      clearStoredToken: true,
    };
  }
  if (mode === "bearer") {
    return {
      kind: "bearer",
      tokenForm: true,
      signout: Boolean(hasToken),
      retry: false,
      clearStoredToken: false,
    };
  }
  return {
    kind: "unknown",
    tokenForm: false,
    signout: false,
    retry: true,
    clearStoredToken: false,
  };
}

export function sentBearerAuth(mode, token) {
  return mode === "bearer" && typeof token === "string" && token.trim() !== "";
}

export function authFailureMessage(mode, token, sentBearer) {
  if (mode === "tailscale") {
    return "Tailscale authentication failed. Sign in with the allowed account and retry.";
  }
  if (mode === "bearer" && sentBearer && sentBearerAuth(mode, token)) {
    return "Invalid or expired bearer token.";
  }
  return "";
}

export function buildAuthHeaders(mode, token, extra) {
  const headers = Object.assign({}, extra || {});
  delete headers.Authorization;
  delete headers.authorization;
  if (sentBearerAuth(mode, token)) {
    headers["Authorization"] = "Bearer " + token.trim();
  }
  return headers;
}

export function isSessionOnline(sess) {
  return Boolean(sess) && sess.connected === true && sess.run_state !== "offline";
}

// An open question on a session the page can still talk to. These come first
// in the list, and one of them is what a fresh page opens. A child session is
// view-only — the server answers its commands with 403 — so it is never
// counted; a sub-agent has no `ask` tool to begin with.
export function isWaitingForAnswer(sess) {
  return (
    isSessionOnline(sess) &&
    sess.run_state === "waiting_ask" &&
    !sess.parent_hub_session_id
  );
}

export function planSelection(sessions, selectedId, streamActive, haltedId) {
  const list = Array.isArray(sessions) ? sessions : [];
  let selected = null;
  if (selectedId) {
    selected = list.find((s) => s && s.hub_session_id === selectedId) || null;
  }
  if (!selected) {
    if (!list.length) {
      return {
        selectedId: null,
        session: null,
        changed: Boolean(selectedId),
        action: "clear",
      };
    }
    selected =
      list.find((s) => isWaitingForAnswer(s)) ||
      // A sub-agent is view only, so a page with nothing selected opens a
      // session of its own when there is one, and falls back to an online
      // sub-agent only when there is not.
      list.find((s) => isSessionOnline(s) && !s.parent_hub_session_id) ||
      list.find((s) => isSessionOnline(s)) ||
      list[0] ||
      null;
  }
  if (!selected) {
    return {
      selectedId: null,
      session: null,
      changed: Boolean(selectedId),
      action: "clear",
    };
  }
  const id = selected.hub_session_id || null;
  const changed = id !== selectedId;
  const halted = Boolean(haltedId && id === haltedId);
  let action;
  if (!isSessionOnline(selected)) {
    action = "offline";
  } else if (halted) {
    action = "halted";
  } else if (changed || !streamActive) {
    action = "start";
  } else {
    action = "keep";
  }
  return { selectedId: id, session: selected, changed, action };
}

// The label an ask card's outcome shows; `answeredText` is what was picked
// when the reply came from this page.
export function askOutcomeLabel(outcome, answeredText) {
  if (outcome === "here") {
    return "Answered here: " + (answeredText || "");
  }
  if (outcome === "elsewhere") {
    return "Answered elsewhere";
  }
  if (outcome === "gone") {
    return "No longer open";
  }
  return "";
}

// Settle the ask cards against the session's open ask queue — the request ids
// the last `ask_queue` event stated (`openAsksFrom` in `src/lib/ask-queue.js`)
// — and the run state, which only words a close.
//
// The queue is the truth about what is still open: a queued question outlives
// the turn that asked it, so a run state that drops to `idle` when that turn
// ends says nothing about it, and closing a card on it left the question
// unanswerable on the page. A card is open while its request id is in the
// queue, and a card answered on this page (`outcome === "here"`) or with a
// reply on its way (`pending`) owns itself until that lands. A card that left
// the queue closes: "Answered elsewhere" when the session moved on, "No longer
// open" when it did not. An unknown queue — `null`, before the first
// `ask_queue` — leaves every card as it is.
export function settleAskCards(items, openIds, runState) {
  if (!Array.isArray(items) || !Array.isArray(openIds)) {
    return false;
  }
  const open = new Set(openIds);
  const movedOn = runState === "running" || runState === "waiting_ask";
  let changed = false;
  for (const item of items) {
    if (!item || item.type !== "ask" || item.pending || item.outcome === "here") {
      continue;
    }
    if (open.has(item.requestId)) {
      if (item.outcome !== null) {
        item.outcome = null;
        item.status = "";
        changed = true;
      }
      continue;
    }
    if (item.outcome !== null) {
      continue;
    }
    const outcome = movedOn ? "elsewhere" : "gone";
    item.outcome = outcome;
    item.status = askOutcomeLabel(outcome);
    changed = true;
  }
  return changed;
}

export function streamHttpAction(status) {
  if (status === 401) {
    return "unauthorized";
  }
  if (status === 404) {
    return "gone";
  }
  if (
    typeof status === "number" &&
    status >= 400 &&
    status < 500 &&
    status !== 408 &&
    status !== 429
  ) {
    return "fatal";
  }
  return "retry";
}

export function clearStreamCursor(state) {
  state.streamEpoch = "";
  state.lastSeq = 0;
  state.lastEventId = null;
  return state;
}

export function applyStreamEnvelope(raw, state, renderEvent, eventId) {
  let env;
  try {
    env = JSON.parse(raw);
  } catch {
    return false;
  }
  if (!env || typeof env !== "object" || Array.isArray(env)) {
    return false;
  }
  if (!env.event || typeof env.event !== "object") {
    return false;
  }
  if (typeof env.stream_epoch !== "string" || !env.stream_epoch) {
    return false;
  }
  if (!Number.isSafeInteger(env.seq) || env.seq < 1) {
    return false;
  }
  if (env.stream_epoch !== state.streamEpoch) {
    state.streamEpoch = env.stream_epoch;
    state.lastSeq = 0;
    state.lastEventId = null;
  }
  if (env.seq <= state.lastSeq) {
    return false;
  }
  state.lastSeq = env.seq;
  const cursor = env.stream_epoch + ":" + env.seq;
  state.lastEventId = eventId === cursor ? eventId : cursor;
  // The envelope carries the event's own stamp (its stream sequence and time),
  // which is what the shared transcript core keys and times entries by.
  renderEvent(env.event, env);
  return true;
}

export function applyStreamControl(raw, state) {
  let ctrl;
  try {
    ctrl = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!ctrl || typeof ctrl !== "object" || Array.isArray(ctrl)) {
    return null;
  }
  if (typeof ctrl.stream_epoch !== "string" || !ctrl.stream_epoch) {
    return null;
  }
  const validOptionalSeq = (value) =>
    value === undefined ||
    value === null ||
    (Number.isSafeInteger(value) && value >= 1);
  if (!validOptionalSeq(ctrl.oldest_seq) || !validOptionalSeq(ctrl.latest_seq)) {
    return null;
  }
  const hasOldest = Number.isSafeInteger(ctrl.oldest_seq);
  const hasLatest = Number.isSafeInteger(ctrl.latest_seq);
  if (ctrl.type === "gap") {
    if (
      !Number.isSafeInteger(ctrl.from_seq) ||
      !Number.isSafeInteger(ctrl.to_seq) ||
      ctrl.from_seq < 1 ||
      ctrl.to_seq < ctrl.from_seq
    ) {
      return null;
    }
    const missed = ctrl.to_seq - ctrl.from_seq + 1;
    return { type: "gap", missed: missed, message: "missed " + missed + " events" };
  }
  if (ctrl.type === "reset") {
    // A reset is a transcript boundary: the page drops the transcript it folded
    // from the stream the reset replaced and folds the replay in again
    // (`resetTranscriptState` in App.svelte, docs/hub.md#stream-replay), so the
    // cursor starts the new epoch at nothing.
    state.streamEpoch = ctrl.stream_epoch;
    state.lastSeq = 0;
    state.lastEventId = null;
    let message = "stream reset";
    if (hasOldest && hasLatest) {
      message += "; replaying events " + ctrl.oldest_seq + "-" + ctrl.latest_seq;
    } else if (hasOldest) {
      message += "; oldest available event " + ctrl.oldest_seq;
    } else if (hasLatest) {
      message += "; latest event " + ctrl.latest_seq;
    } else {
      message += "; replaying from the beginning";
    }
    return { type: "reset", message: message };
  }
  return null;
}

export function applySessionEvent(sess, ev) {
  if (!sess || typeof sess !== "object" || !ev || typeof ev !== "object") {
    return false;
  }
  let next;
  switch (ev.kind) {
    case "turn_start":
      next = "running";
      break;
    case "status_update":
      next = typeof ev.run_state === "string" ? ev.run_state : "";
      break;
    case "ask_prompt":
      next = "waiting_ask";
      break;
    case "turn_end":
      if (sess.run_state === "offline" || sess.connected === false) {
        return false;
      }
      next = "idle";
      break;
    default:
      return false;
  }
  if (!next || sess.run_state === next) {
    return false;
  }
  sess.run_state = next;
  return true;
}

export function applyAskReplyResult(sessions, hubSessionId, ok) {
  if (!ok || !Array.isArray(sessions)) {
    return false;
  }
  const sess = sessions.find(
    (candidate) => candidate && candidate.hub_session_id === hubSessionId,
  );
  if (!sess) {
    return false;
  }
  const changed = sess.run_state !== "running";
  sess.run_state = "running";
  return changed;
}

export function createSessionRefreshController(fetchSessions, applySessions, onError) {
  let inFlight = false;
  let rerun = false;
  let version = 0;

  async function refresh() {
    if (inFlight) {
      rerun = true;
      return;
    }
    inFlight = true;
    try {
      do {
        rerun = false;
        const startedVersion = version;
        let ok = true;
        let list;
        try {
          list = await fetchSessions();
        } catch (err) {
          ok = false;
          if (startedVersion === version && onError) {
            onError(err);
          }
        }
        if (!ok) {
          if (startedVersion !== version) {
            rerun = true;
          }
          continue;
        }
        if (startedVersion === version) {
          applySessions(list);
        } else {
          rerun = true;
        }
      } while (rerun);
    } finally {
      inFlight = false;
    }
  }

  function invalidate() {
    version += 1;
    if (inFlight) {
      rerun = true;
    }
  }

  return {
    refresh,
    invalidate,
    isInFlight: () => inFlight,
    version: () => version,
  };
}

export function createSseParser(onEvent) {
  const decoder = new TextDecoder();
  let buffer = "";
  let dataLines = [];
  let eventId = null;
  let eventType = "message";

  function dispatch() {
    if (!dataLines.length) {
      eventId = null;
      eventType = "message";
      return;
    }
    const data = dataLines.join("\n");
    const id = eventId;
    const type = eventType;
    dataLines = [];
    eventId = null;
    eventType = "message";
    onEvent({ id: id, event: type, data: data });
  }

  function processLine(rawLine) {
    const line = rawLine.endsWith("\r") ? rawLine.slice(0, -1) : rawLine;
    if (line === "") {
      dispatch();
      return;
    }
    if (line.startsWith(":")) {
      return;
    }
    const colon = line.indexOf(":");
    const field = colon === -1 ? line : line.slice(0, colon);
    let value = colon === -1 ? "" : line.slice(colon + 1);
    if (value.startsWith(" ")) {
      value = value.slice(1);
    }
    if (field === "data") {
      dataLines.push(value);
    } else if (field === "event") {
      eventType = value || "message";
    } else if (field === "id") {
      eventId = value;
    }
  }

  function processText(text, flush) {
    buffer += text;
    let newline = buffer.indexOf("\n");
    while (newline !== -1) {
      processLine(buffer.slice(0, newline));
      buffer = buffer.slice(newline + 1);
      newline = buffer.indexOf("\n");
    }
    if (flush) {
      if (buffer.length > 0) {
        processLine(buffer);
        buffer = "";
      }
      dispatch();
    }
  }

  return {
    push(chunk) {
      if (chunk && chunk.length) {
        processText(decoder.decode(chunk, { stream: true }), false);
      }
    },
    finish() {
      processText(decoder.decode(), true);
    },
  };
}
