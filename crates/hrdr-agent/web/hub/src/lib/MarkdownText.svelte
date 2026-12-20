<script>
  import { onDestroy, untrack } from "svelte";
  import {
    STREAM_MARKDOWN_INTERVAL_MS,
    renderMarkdown,
    renderMarkdownCached,
  } from "./markdown.js";

  let { text = "", streaming = false, entryKey = "markdown" } = $props();

  const initial = untrack(() => ({
    text: String(text ?? ""),
    key: entryKey,
    streaming: Boolean(streaming),
  }));
  let initialHtml = "";
  if (!initial.streaming) {
    initialHtml = renderMarkdownCached(initial.key, initial.text);
  }

  let html = $state(initialHtml);
  let renderedText = initial.streaming ? null : initial.text;
  let renderedKey = initial.streaming ? null : initial.key;
  let renderedStreaming = false;
  let timer = null;
  let destroyed = false;

  function parseStreamingNow() {
    timer = null;
    if (destroyed) {
      return;
    }
    const current = String(text ?? "");
    html = renderMarkdown(current);
    renderedText = current;
    renderedKey = entryKey;
    renderedStreaming = true;
  }

  $effect(() => {
    const nextText = String(text ?? "");
    const nextKey = entryKey;
    if (streaming) {
      if (
        nextText !== renderedText ||
        nextKey !== renderedKey ||
        !renderedStreaming
      ) {
        if (timer === null) {
          timer = setTimeout(parseStreamingNow, STREAM_MARKDOWN_INTERVAL_MS);
        }
      }
      return;
    }
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
    if (
      renderedStreaming ||
      nextText !== renderedText ||
      nextKey !== renderedKey
    ) {
      html = renderMarkdownCached(nextKey, nextText);
      renderedText = nextText;
      renderedKey = nextKey;
      renderedStreaming = false;
    }
  });

  onDestroy(() => {
    destroyed = true;
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  });
</script>

<div class="markdown-body">{@html html}</div>
