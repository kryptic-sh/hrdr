<script>
  import { onMount, untrack } from "svelte";
  import TranscriptItem from "./TranscriptItem.svelte";

  let {
    item,
    onAskReply,
    onToggleActivity = () => {},
    streaming = false,
    onMeasure,
    measureEpoch = 0,
  } = $props();
  let rowEl = $state(null);

  function reportHeight(height) {
    if (Number.isFinite(height) && height > 0) {
      onMeasure(untrack(() => item.id), height);
    }
  }

  function measureRow() {
    if (!rowEl) return;
    const rect = rowEl.getBoundingClientRect();
    if (rect && rect.height > 0) {
      reportHeight(rect.height);
      return;
    }
    reportHeight(rowEl.offsetHeight);
  }

  function entryHeight(entry) {
    const borderHeight = entry.borderBoxSize?.[0]?.blockSize;
    if (Number.isFinite(borderHeight) && borderHeight > 0) {
      return borderHeight;
    }
    const contentHeight = entry.contentRect?.height;
    if (Number.isFinite(contentHeight) && contentHeight > 0) {
      return contentHeight;
    }
    const rectHeight = rowEl.getBoundingClientRect().height;
    if (Number.isFinite(rectHeight) && rectHeight > 0) {
      return rectHeight;
    }
    return rowEl.offsetHeight;
  }

  $effect(() => {
    measureEpoch;
    const node = rowEl;
    if (!node) return;
    untrack(measureRow);
  });

  onMount(() => {
    if (typeof ResizeObserver === "function" && rowEl) {
      const observer = new ResizeObserver((entries) => {
        for (const entry of entries) {
          reportHeight(entryHeight(entry));
        }
      });
      observer.observe(rowEl);
      return () => observer.disconnect();
    }
    if (typeof MutationObserver === "function" && rowEl) {
      const observer = new MutationObserver(() => {
        measureRow();
      });
      observer.observe(rowEl, {
        attributes: true,
        childList: true,
        characterData: true,
        subtree: true,
      });
      return () => observer.disconnect();
    }
    return undefined;
  });
</script>

<div class="transcript-item" data-item-id={item.id} bind:this={rowEl}>
  <TranscriptItem {item} {onAskReply} {onToggleActivity} {streaming} />
</div>
