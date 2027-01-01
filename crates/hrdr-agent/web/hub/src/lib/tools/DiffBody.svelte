<script>
  // The `edit` / `replace` card body: the patch in colour, the tool's own
  // summary line, and the `[lsp]` diagnostics block beside it in its own
  // warning colour. `replace` also shows the pattern and its scope.
  import ToolOutput from "./ToolOutput.svelte";

  let { detail, status } = $props();

  const DIFF_LIMIT = 200;

  let diff = $derived(detail.diff);
  let showAll = $state(false);
  let visible = $derived(diff ? (showAll ? diff.lines : diff.lines.slice(0, DIFF_LIMIT)) : []);
  let hidden = $derived(Math.max(0, (diff?.lines.length ?? 0) - DIFF_LIMIT));
  let diagnostics = $derived(diff?.diagnostics ?? []);
</script>

{#if detail.pattern}
  <div class="tool-section">
    <div class="tool-label">Pattern</div>
    <pre class="tool-pattern tool-diff"><span class="diff-line diff-remove">{detail.pattern}</span>{#if detail.replacement}<span class="diff-line diff-add">{detail.replacement}</span>{/if}</pre>
    {#if detail.glob}
      <div class="tool-pills">
        <span class="tool-chip">glob {detail.glob}</span>
      </div>
    {/if}
  </div>
{/if}
{#if diff}
  <div class="tool-section">
    <div class="tool-label">Diff</div>
    {#if diff.summary}
      <div class="tool-summary-text">{diff.summary}</div>
    {/if}
    <pre class="tool-pre tool-diff">{#each visible as line, index (index)}<span class={"diff-line diff-" + line.kind}>{line.text}</span>{/each}</pre>
    {#if hidden > 0}
      <button
        type="button"
        class="tool-more"
        aria-expanded={showAll}
        onclick={() => (showAll = !showAll)}
      >{showAll ? "Show less" : "Show " + hidden + " more lines"}</button>
    {/if}
  </div>
  {#if diagnostics.length > 0}
    <div class="tool-section tool-lsp">
      <div class="tool-label">Diagnostics</div>
      <pre class="tool-pre tool-lsp-pre">{diagnostics.join("\n")}</pre>
    </div>
  {/if}
{:else if status === "err"}
  <div class="tool-section">
    <ToolOutput
      lines={(detail.result || "").split("\n")}
      limit={12}
      tone="error"
      label="Error"
    />
  </div>
{:else if detail.result}
  <div class="tool-section">
    <ToolOutput lines={detail.result.split("\n")} limit={12} label="Result" />
  </div>
{/if}
