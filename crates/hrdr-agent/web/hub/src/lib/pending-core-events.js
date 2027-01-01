// Hub transcript events that arrive before the shared core is ready.
//
// The core is the only folder of the transcript, so an event that beats it
// waits rather than being dropped. The queue is bounded: a core that neither
// resolves nor fails would otherwise keep every stream event of the session
// for the life of the page.

/** How many core events may wait for the core; the oldest is dropped past it. */
export const MAX_PENDING_CORE_EVENTS = 500;

/**
 * A bounded queue of `{ event, envelope }` pairs waiting for the core, oldest
 * dropped past `limit`.
 */
export function createPendingCoreEvents(limit = MAX_PENDING_CORE_EVENTS) {
  let items = [];
  return {
    push(item) {
      items.push(item);
      if (items.length > limit) {
        items = items.slice(items.length - limit);
      }
    },
    /** Everything queued, leaving the queue empty. */
    take() {
      const taken = items;
      items = [];
      return taken;
    },
    /** Drop everything queued. */
    clear() {
      items = [];
    },
  };
}
