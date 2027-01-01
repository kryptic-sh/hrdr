<script>
  // One bounded block of tool output lines with a "show more" control: a long
  // `read`, build log or tool result is cut at `limit` lines with the count of
  // what is left, and the reader opens the rest themselves.
  let {
    lines = [],
    limit = 20,
    tone = "",
    label = "",
  } = $props();

  let showAll = $state(false);
  let hidden = $derived(Math.max(0, lines.length - limit));
  let visible = $derived(showAll ? lines : lines.slice(0, limit));
</script>

<div class={tone === "error" ? "tool-output tool-output-error" : "tool-output"}>
  {#if label}
    <div class="tool-label">{label}</div>
  {/if}
  <pre class={tone === "error" ? "tool-pre tool-pre-error" : "tool-pre"}>{visible.join("\n")}</pre>
  {#if hidden > 0}
    <button
      type="button"
      class="tool-more"
      aria-expanded={showAll}
      onclick={() => (showAll = !showAll)}
    >{showAll ? "Show less" : "Show " + hidden + " more lines"}</button>
  {/if}
</div>
