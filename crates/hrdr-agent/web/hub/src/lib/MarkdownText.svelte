<script>
  import { onDestroy, untrack } from "svelte";
  import {
    STREAM_MARKDOWN_INTERVAL_MS,
    renderMarkdown,
    renderMarkdownCached,
  } from "./markdown.js";
  import {
    codeHighlighterGeneration,
    onCodeHighlighterChange,
  } from "./highlight.js";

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
  // Bumped when the shared code highlighter is installed or removed, so a block
  // rendered before that is rendered again with the new highlighter. Subscribed
  // here, during setup, so an install cannot fall between the first render and
  // the subscription.
  let highlighterRevision = $state(codeHighlighterGeneration());
  let renderedHighlighterRevision = codeHighlighterGeneration();
  const unsubscribeHighlighter = onCodeHighlighterChange(() => {
    highlighterRevision = codeHighlighterGeneration();
  });

  function parseStreamingNow() {
    timer = null;
    if (destroyed) {
      return;
    }
    const current = String(text ?? "");
    html = renderMarkdown(current, { streaming: true });
    renderedText = current;
    renderedKey = entryKey;
    renderedStreaming = true;
    renderedHighlighterRevision = highlighterRevision;
  }

  $effect(() => {
    const nextText = String(text ?? "");
    const nextKey = entryKey;
    const nextHighlighterRevision = highlighterRevision;
    if (streaming) {
      if (
        nextText !== renderedText ||
        nextKey !== renderedKey ||
        nextHighlighterRevision !== renderedHighlighterRevision ||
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
      nextKey !== renderedKey ||
      nextHighlighterRevision !== renderedHighlighterRevision
    ) {
      html = renderMarkdownCached(nextKey, nextText);
      renderedText = nextText;
      renderedKey = nextKey;
      renderedStreaming = false;
      renderedHighlighterRevision = nextHighlighterRevision;
    }
  });

  onDestroy(() => {
    destroyed = true;
    unsubscribeHighlighter();
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  });
</script>

<div class="markdown-body">{@html html}</div>
