<script>
  // The `read` card body: numbered file content, highlighted when the shared
  // highlighter claims the file's language, with the range the call read. A
  // failed call shows its error text instead.
  import FailureText from "./FailureText.svelte";
  import { highlightedLines } from "./code.js";
  import ToolOutput from "./ToolOutput.svelte";

  let { detail, status = "ok", failure = "" } = $props();

  const READ_LIMIT = 120;

  let showAll = $state(false);
  let spans = $derived(
    detail.rows ? highlightedLines(detail.lang, detail.rows.map((row) => row.text)) : null,
  );
  let visible = $derived(
    detail.rows ? (showAll ? detail.rows : detail.rows.slice(0, READ_LIMIT)) : [],
  );
  let hidden = $derived(Math.max(0, (detail.rows?.length ?? 0) - READ_LIMIT));
</script>

<div class="tool-section">
  <div class="tool-label">Content</div>
  {#if status === "err"}
    <FailureText text={failure} fallback="read failed" />
  {:else if detail.rows}
    <div class="tool-code tool-code-numbered">
      {#each visible as row, index (row.no)}
        <div class="code-line">
          <span class="code-no">{row.no}</span>
          <span class="code-text">{#if spans}{#each spans[index] as span, at (at)}<span class={"hl-" + span.color}>{span.text}</span>{/each}{:else}{row.text}{/if}</span>
        </div>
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
  {:else if detail.text}
    <ToolOutput lines={detail.text.split("\n")} limit={READ_LIMIT} />
  {:else}
    <div class="tool-empty">no content</div>
  {/if}
  {#if detail.note}
    <div class="tool-note">{detail.note}</div>
  {/if}
</div>
