<script>
  // The `fetch` and `search` card bodies: a fetched page as an expandable text
  // block with its host and overflow notes, or a search's numbered hit cards.
  // A hit's link is drawn only when `safeUrl` accepts it, and it opens in a new
  // tab without a referrer. Hits are keyed by their place in the list: a title
  // holding a newline can repeat the ordinal its line stated.
  import FailureText from "./FailureText.svelte";
  import ToolOutput from "./ToolOutput.svelte";
  import { safeUrl } from "./web.js";

  let { family, detail, status = "ok", failure = "" } = $props();

  const PAGE_LIMIT = 30;
</script>

{#if family === "fetch"}
  <div class="tool-section">
    <div class="tool-label">Page</div>
    {#if status === "err"}
      <FailureText text={failure} fallback="fetch failed" />
    {:else}
      {#if detail.url && safeUrl(detail.url)}
        <a class="web-link" href={safeUrl(detail.url)} target="_blank" rel="noopener noreferrer">{detail.host || detail.url}</a>
      {:else if detail.url}
        <div class="web-url">{detail.url}</div>
      {/if}
      {#if detail.text}
        <ToolOutput lines={detail.text.split("\n")} limit={PAGE_LIMIT} />
      {:else}
        <div class="tool-empty">no content</div>
      {/if}
      {#if detail.notes.length > 0}
        <div class="tool-note">{detail.notes.join("\n")}</div>
      {/if}
    {/if}
  </div>
{:else}
  <div class="tool-section">
    <div class="tool-label">Results</div>
    {#if status === "err"}
      <FailureText text={failure} fallback="search failed" />
    {:else}
      {#if detail.hits.length === 0}
        <div class="tool-empty">no results</div>
      {/if}
      {#each detail.hits as hit, index (index)}
        <div class="web-hit">
          <span class="web-hit-index">{hit.index}</span>
          <div class="web-hit-body">
            {#if hit.url && safeUrl(hit.url)}
              <a class="web-hit-title" href={safeUrl(hit.url)} target="_blank" rel="noopener noreferrer">{hit.title || hit.url}</a>
            {:else}
              <span class="web-hit-title">{hit.title}</span>
            {/if}
            {#if hit.domain}
              <span class="web-hit-domain">{hit.domain}</span>
            {/if}
            {#if hit.snippet}
              <div class="web-hit-snippet">{hit.snippet}</div>
            {/if}
          </div>
        </div>
      {/each}
      {#if detail.notes.length > 0}
        <div class="tool-note">{detail.notes.join("\n")}</div>
      {/if}
    {/if}
  </div>
{/if}
