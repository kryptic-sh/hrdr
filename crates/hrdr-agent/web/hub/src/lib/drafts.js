// Per-session composer drafts: the half-written prompt each session was left
// with, keyed by its hub session id. Kept in memory only — the composer shows
// the selected session's draft, which the app swaps in on every selection
// change.

export function createDraftStore() {
  const drafts = new Map();
  return {
    // Remember `text` as the draft of `sessionId`.
    store(sessionId, text) {
      drafts.set(sessionId, text);
    },
    // The draft of `sessionId`, or the empty string.
    textFor(sessionId) {
      return drafts.get(sessionId) ?? "";
    },
    // A send clears its own session's draft, even when the user has switched
    // away while it was in flight.
    clear(sessionId) {
      drafts.set(sessionId, "");
    },
    reset() {
      drafts.clear();
    },
  };
}
