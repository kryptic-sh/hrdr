// The PWA's seam to the shared transcript core (`hrdr-transcript-wasm`).
//
// The hub wire carries `HubEvent`s (crates/hrdr-agent/src/hub/protocol.rs);
// the core folds stamped canonical records — `Event` bodies through `apply`
// (crates/hrdr-transcript/src/event.rs) and `.jsonl` record lines through
// `fold` (crates/hrdr-transcript/src/record.rs). This module is the one
// translation between the two and the place the core's patches are applied to
// the PWA's cached view: it holds no transcript folding, grouping, coalescing
// or timing of its own — the core owns every one of those, and the PWA renders
// what the core reports.

/**
 * Each hub wire event that is a transcript record, with the two shapes the core
 * takes it in: its `EventBody` for `apply` and the durable record line for
 * `fold`. A hub event absent here is session UI state, not a transcript record.
 */
const HUB_RECORDS = {
  // A user turn: typed in the TUI, sent from the hub or queued mid-turn.
  user_message: {
    body: (ev) => ({ steered: String(ev.text ?? "") }),
    record: (ev) => ({ t: "steered", text: String(ev.text ?? "") }),
  },
  text_delta: {
    body: (ev) => ({ text: String(ev.text ?? "") }),
    record: (ev) => ({ t: "text", chunk: String(ev.text ?? "") }),
  },
  reasoning_delta: {
    body: (ev) => ({ reasoning: String(ev.text ?? "") }),
    record: (ev) => ({ t: "reasoning", text: String(ev.text ?? "") }),
  },
  tool_start: {
    body: (ev) => ({
      tool_start: {
        id: String(ev.id ?? ""),
        name: String(ev.name ?? ""),
        args: String(ev.args ?? ""),
      },
    }),
    record: (ev) => ({
      t: "tool_start",
      id: String(ev.id ?? ""),
      name: String(ev.name ?? ""),
      args: String(ev.args ?? ""),
    }),
  },
  tool_output: {
    body: (ev) => ({
      tool_output: { id: String(ev.id ?? ""), chunk: String(ev.chunk ?? "") },
    }),
    record: (ev) => ({
      t: "tool_output",
      id: String(ev.id ?? ""),
      chunk: String(ev.chunk ?? ""),
    }),
  },
  tool_end: {
    body: (ev) => ({
      tool_end: {
        id: String(ev.id ?? ""),
        name: String(ev.name ?? ""),
        result: String(ev.result ?? ""),
        ok: Boolean(ev.ok),
      },
    }),
    record: (ev) => ({
      t: "tool_end",
      id: String(ev.id ?? ""),
      name: String(ev.name ?? ""),
      result: String(ev.result ?? ""),
      ok: Boolean(ev.ok),
    }),
  },
  notice: {
    body: (ev) => ({ notice: String(ev.message ?? "") }),
    record: (ev) => ({ t: "notice", msg: String(ev.message ?? "") }),
  },
};

/**
 * The core's stamped `Event` JSON for one hub stream event, or `null` when the
 * hub event is not a transcript record (a turn marker, a run state, an ask
 * prompt or a usage line are hub UI state).
 *
 * The stamp is the hub envelope's: its `seq` is the session stream's own
 * sequence (per log epoch, so a replay of the same events repeats the same
 * keys) and its `ts` is unix **seconds** where the core's `at_ms` is unix
 * milliseconds.
 */
export function coreEventJson(ev, envelope) {
  if (!ev || typeof ev !== "object") {
    return null;
  }
  const entry = HUB_RECORDS[ev.kind];
  if (!entry) {
    return null;
  }
  return JSON.stringify({
    seq: stampSeq(envelope),
    at_ms: stampMs(envelope),
    body: entry.body(ev),
  });
}

/** The durable record line one hub stream event stands for, or `null`. */
export function coreRecordJson(ev, envelope) {
  if (!ev || typeof ev !== "object") {
    return null;
  }
  const entry = HUB_RECORDS[ev.kind];
  if (!entry) {
    return null;
  }
  return JSON.stringify({
    ...entry.record(ev),
    seq: stampSeq(envelope),
    at_ms: stampMs(envelope),
  });
}

function stampSeq(envelope) {
  const seq = envelope?.seq;
  return Number.isSafeInteger(seq) && seq >= 0 ? seq : 0;
}

function stampMs(envelope) {
  const seconds = envelope?.ts;
  return Number.isSafeInteger(seconds) && seconds >= 0 ? seconds * 1000 : 0;
}

/**
 * A core transcript held by the PWA: one `Transcript` instance from the loaded
 * wasm module, folding the hub's events in. `apply` takes one live event and
 * returns the core's incremental patch; `fold` folds a batch into a fresh
 * state and returns the full view. Patching and folding are the core's work;
 * this only moves JSON across the boundary.
 */
export class CoreTranscript {
  constructor(Transcript) {
    this.Transcript = Transcript;
    this.core = new Transcript();
  }

  /**
   * Fold one hub event, returning the core's patch, or `null` when the event
   * carries no transcript record. Throws when the core refuses the event.
   */
  applyHubEvent(ev, envelope) {
    const json = coreEventJson(ev, envelope);
    if (!json) {
      return null;
    }
    return JSON.parse(this.core.apply(json));
  }

  /**
   * Fold a batch of hub events (`[{ event, envelope }]`) into a fresh state
   * and return the full view: entries, activity sections, skipped lines and
   * the session cost. Each event goes in as the record line it stands for; the
   * host's clock is the fallback time for legacy unstamped records, which the
   * hub's events never are.
   */
  foldHubEvents(events) {
    const lines = [];
    for (const item of events || []) {
      const json = coreRecordJson(item?.event, item?.envelope);
      if (json) {
        lines.push(json);
      }
    }
    return JSON.parse(this.core.fold(lines.join("\n"), Date.now()));
  }

  /**
   * Drop the core's state and start a fresh one: another session's stream, or
   * the replay a stream `Reset` starts (`resetTranscriptState` in App.svelte).
   */
  reset() {
    this.core.free();
    this.core = new this.Transcript();
  }

  /** Release the wasm state. */
  free() {
    if (this.core) {
      this.core.free();
      this.core = null;
    }
  }
}

/**
 * Apply one core patch to the cached view (`{ entries, sections }`), in place.
 * Entry operations are applied in the order the core reported them, and the
 * cached section list is replaced from `sections_from` on.
 */
export function applyCorePatch(view, patch) {
  for (const op of patch.entry_ops || []) {
    switch (op.op) {
      case "push":
        view.entries[op.index] = op.entry;
        break;
      case "replace":
        view.entries[op.index] = op.entry;
        break;
      case "append_text": {
        const entry = view.entries[op.index];
        if (entry?.kind === "assistant") {
          entry.data = String(entry.data ?? "") + op.delta;
        } else if (entry?.kind === "reasoning" && entry.data) {
          entry.data.text = String(entry.data.text ?? "") + op.delta;
        }
        break;
      }
      case "append_result": {
        const entry = view.entries[op.index];
        if (entry?.kind === "tool" && entry.data) {
          entry.data.result = String(entry.data.result ?? "") + op.delta;
        }
        break;
      }
      case "settle_thought": {
        const entry = view.entries[op.index];
        if (entry?.kind === "reasoning" && entry.data) {
          entry.data.took_ms = op.took_ms;
        }
        break;
      }
      default:
        break;
    }
  }
  const from = patch.sections_from;
  if (!Number.isSafeInteger(from) || from < 0 || from > view.sections.length) {
    // The bridge guarantees `sections_from <= len` (it truncates its own
    // section cache), so anything else is a divergence between the page's view
    // and the core's: refuse it rather than leave stale sections behind.
    throw new Error(
      "sections_from " +
        String(from) +
        " is out of range for " +
        String(view.sections.length) +
        " cached sections",
    );
  }
  view.sections.splice(
    from,
    view.sections.length - from,
    ...(patch.sections || []),
  );
  return view;
}

/**
 * The activity section holding `index` as a renderable member, or `null`.
 */
export function sectionMemberOf(sections, index) {
  for (const section of sections || []) {
    if (section.members.includes(index)) {
      return section;
    }
  }
  return null;
}

/** The text of a core entry whose kind the PWA has no rendering for. */
export function entryText(entry) {
  const data = entry?.data;
  if (typeof data === "string") {
    return data;
  }
  if (typeof data?.text === "string") {
    return data.text;
  }
  if (typeof data?.result === "string") {
    return data.result;
  }
  return "";
}

// A tool call's render fields from the core's `EntryKind::Tool`.
export function toolRenderFields(data) {
  return {
    type: "tool",
    name: String(data?.name || "tool"),
    args: typeof data?.args === "string" ? data.args : "",
    result: typeof data?.result === "string" ? data.result : "",
    status: data?.done ? (data.ok ? "ok" : "err") : "running",
  };
}

/**
 * The render fields one core entry draws: a plain, presentation-only mapping
 * from the core's `Entry` (`crates/hrdr-transcript/src/transcript.rs`). `null`
 * for a kind the transcript does not show on its own.
 */
export function entryRenderFields(entry) {
  switch (entry?.kind) {
    case "user":
      return { type: "user", text: String(entry.data ?? "") };
    case "assistant":
      return { type: "assistant", text: String(entry.data ?? "") };
    case "reasoning":
      return {
        type: "reasoning",
        text: String(entry.data?.text ?? ""),
      };
    case "tool":
      return toolRenderFields(entry.data);
    case "system":
      return systemRenderFields(String(entry.data ?? ""));
    default:
      return { type: "notice", text: entryText(entry) };
  }
}

/**
 * A `Notice` event folds to a `System` entry; the one carrying the core's
 * error marker (`ERROR_NOTICE_MARKER`) is the turn's error card. The marker is
 * stripped because the card says "Turn error:" itself.
 */
export function systemRenderFields(text) {
  if (text.startsWith("[error]")) {
    return {
      type: "error",
      text: "Turn error: " + text.replace(/^\[error\]\s*/, ""),
      errorNotice: true,
    };
  }
  return { type: "notice", text };
}
