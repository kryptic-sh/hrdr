// Scroll correction for measured transcript rows: the delta that keeps the
// first visible entry in place, collected once per microtask batch of
// measurements and held back while a finger owns the scroll.

import { captureAnchor, totalHeightBefore } from "./window.js";

// How far the first visible entry moved because entries above it changed
// height — the scroll adjustment that keeps the text under the reader still.
// Returns `null` when nothing above it moved enough to matter, or when the
// anchor is no longer part of the transcript.
export function correctionFor(beforeHeights, afterHeights, scrollTop, items) {
  const anchor = captureAnchor(beforeHeights, scrollTop);
  if (!anchor || anchor.index >= items.length) {
    return null;
  }
  const delta =
    totalHeightBefore(afterHeights, anchor.index) - (anchor.offset + scrollTop);
  if (Math.abs(delta) <= 0.5) {
    return null;
  }
  return { delta, itemId: items[anchor.index].id, offset: anchor.offset };
}

// Collects the measurements of one microtask batch and flushes them once, so a
// burst of mounting rows (one ResizeObserver delivery, or the burst that
// follows a stream frame) corrects with one walk of the height list instead of
// one per row. The batch closes on a microtask, not a frame: a correction is
// computed over the heights as they stood, not a layout the browser has since
// reflowed. `cancel` drops a flush that has not run yet — a width change or a
// transcript reset invalidates the snapshot it would correct from.
export function createMicrotaskBatcher(flush) {
  let scheduled = false;
  return {
    isPending: () => scheduled,
    schedule() {
      if (scheduled) {
        return;
      }
      scheduled = true;
      queueMicrotask(() => {
        if (!scheduled) {
          return;
        }
        scheduled = false;
        flush();
      });
    },
    cancel() {
      scheduled = false;
    },
  };
}

// Scroll correction held back while a touch or pointer gesture owns the
// scroll. A wheel is corrected at once, but a correction applied under a
// finger fights it, so those deltas are collected here and applied when the
// gesture ends.
export function createDeferredCorrection() {
  let deferred = 0;
  return {
    add(delta) {
      deferred += delta;
    },
    take() {
      const delta = deferred;
      deferred = 0;
      return delta;
    },
    drop() {
      deferred = 0;
    },
    pending: () => deferred,
  };
}
