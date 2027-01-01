<script>
  // The `write` card body: the file's contents from the args, highlighted by
  // the path's language, plus the tool's own result line (created, or the
  // refusal's error text).
  import ToolOutput from "./ToolOutput.svelte";
  import { highlightedLines } from "./code.js";

  let { detail, status } = $props();

  const WRITE_LIMIT = 80;

  let showAll = $state(false);
  let spans = $derived(
    detail.lines.length > 0 ? highlightedLines(detail.lang, detail.lines) : null,
  );
  let visible = $derived(showAll ? detail.lines : detail.lines.slice(0, WRITE_LIMIT));
  let hidden = $derived(Math.max(0, detail.lines.length - WRITE_LIMIT));
</script>

<div class="tool-section">
  <div class="tool-label">Contents</div>
  {#if detail.lines.length > 0}
    <div class="tool-code">
      {#each visible as line, index (index)}
        <div class="code-line"><span class="code-text">{#if spans}{#each spans[index] as span, at (at)}<span class={"hl-" + span.color}>{span.text}</span>{/each}{:else}{line}{/if}</span></div>
      {/each}
    </div>
    {#if hidden > 0}
      <button
        type="button"
        class="tool-more"
        aria-expanded={showAll}
        onclick={() => (showAll = !showAll)}
      >{showAll ? "Show less" : "Show " + hidden + " more lines"}</button>
    {/if}
  {:else}
    <div class="tool-empty">no content</div>
  {/if}
</div>
{#if detail.result && (status === "err" || !detail.badge)}
  <div class="tool-section">
    <ToolOutput
      lines={detail.result.split("\n")}
      limit={12}
      tone={status === "err" ? "error" : ""}
      label="Result"
    />
  </div>
{/if}
