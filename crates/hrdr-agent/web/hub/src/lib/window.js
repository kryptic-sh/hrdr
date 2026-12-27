// Pure viewport windowing and transcript retention helpers for the hub PWA.

export const WINDOW_ESTIMATE_HEIGHT = 72;
export const WINDOW_OVERSCAN = 8;
export const WINDOW_FALLBACK_VIEWPORT = 800;
export const MAX_RETAINED_ITEMS = 1000;

function normalizedHeight(value) {
  return Number.isFinite(value) && value > 0
    ? value
    : WINDOW_ESTIMATE_HEIGHT;
}

function buildOffsets(itemHeights) {
  const isList = Array.isArray(itemHeights);
  const count = isList
    ? itemHeights.length
    : Math.max(0, Math.floor(Number(itemHeights) || 0));
  const offsets = new Array(count + 1);
  offsets[0] = 0;
  for (let index = 0; index < count; index += 1) {
    offsets[index + 1] =
      offsets[index] +
      (isList ? normalizedHeight(itemHeights[index]) : WINDOW_ESTIMATE_HEIGHT);
  }
  return { count, offsets, totalHeight: offsets[count] };
}

function findFirstEndingAfter(offsets, count, position) {
  let low = 0;
  let high = count;
  while (low < high) {
    const middle = (low + high) >> 1;
    if (offsets[middle + 1] > position) {
      high = middle;
    } else {
      low = middle + 1;
    }
  }
  return low;
}

function findFirstStartingAtOrAfter(offsets, count, position) {
  let low = 0;
  let high = count;
  while (low < high) {
    const middle = (low + high) >> 1;
    if (offsets[middle] >= position) {
      high = middle;
    } else {
      low = middle + 1;
    }
  }
  return low;
}

export function computeWindow(
  itemHeights,
  scrollTop,
  viewportHeight = WINDOW_FALLBACK_VIEWPORT,
) {
  const { count, offsets, totalHeight } = buildOffsets(itemHeights);
  const viewport =
    Number.isFinite(viewportHeight) && viewportHeight > 0
      ? viewportHeight
      : WINDOW_FALLBACK_VIEWPORT;
  const scroll = Number.isFinite(scrollTop) && scrollTop > 0 ? scrollTop : 0;

  let firstVisible = 0;
  let visibleEnd = 0;
  if (count > 0) {
    firstVisible = Math.min(
      count - 1,
      findFirstEndingAfter(offsets, count, scroll),
    );
    visibleEnd = findFirstStartingAtOrAfter(
      offsets,
      count,
      scroll + viewport,
    );
    if (visibleEnd <= firstVisible) {
      visibleEnd = Math.min(count, firstVisible + 1);
    }
  }
  const start = Math.min(
    count,
    Math.max(0, firstVisible - WINDOW_OVERSCAN),
  );
  const end = Math.min(
    count,
    Math.max(start, visibleEnd + WINDOW_OVERSCAN),
  );
  return {
    start,
    end,
    topSpacer: offsets[start],
    bottomSpacer: totalHeight - offsets[end],
    totalHeight,
  };
}

export function trimmedItemCount(
  itemCount,
  maxRetained = MAX_RETAINED_ITEMS,
) {
  return Math.max(0, Math.floor(Number(itemCount) || 0) - maxRetained);
}

export function anchoredScrollTop(scrollTop, removedHeight, nearBottom) {
  if (nearBottom || removedHeight <= 0) {
    return scrollTop;
  }
  return Math.max(0, scrollTop - removedHeight);
}

export function captureAnchor(itemHeights, scrollTop) {
  const { count, offsets } = buildOffsets(itemHeights);
  if (count === 0) return null;
  const scroll = Number.isFinite(scrollTop) && scrollTop > 0 ? scrollTop : 0;
  const index = Math.min(
    count - 1,
    findFirstEndingAfter(offsets, count, scroll),
  );
  return { index, offset: offsets[index] - scroll };
}

// Total height of the entries before `index`, used to keep the first visible
// entry in place when entries above it change height.
export function totalHeightBefore(itemHeights, index) {
  const { count, offsets } = buildOffsets(itemHeights);
  const clamped = Math.min(Math.max(Math.floor(Number(index) || 0), 0), count);
  return offsets[clamped];
}

export function scrollTopForAnchor(itemHeights, index, offset) {
  const { count, offsets } = buildOffsets(itemHeights);
  if (count === 0 || index < 0 || index >= count) return 0;
  const relativeOffset = Number.isFinite(offset) ? offset : 0;
  return Math.max(0, offsets[index] - relativeOffset);
}
