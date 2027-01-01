<script>
  // The generic tool card body — an MCP tool, a skill or any tool without a
  // card of its own: one `key  value` row per argument (clipped to a line and
  // bounded), then the output block with error styling and a copy button. Raw
  // JSON is never dumped; an argument that is not a JSON object shows as one
  // clipped line.
  import ToolOutput from "./ToolOutput.svelte";

  let { detail, status } = $props();

  const ARG_LIMIT = 8;
  const OUTPUT_LIMIT = 20;

  let showArgs = $state(false);
  let visible = $derived(showArgs ? detail.rows : detail.rows.slice(0, ARG_LIMIT));
  let hidden = $derived(Math.max(0, detail.rows.length - ARG_LIMIT));
  let argsText = $derived(
    detail.rows.length > 0
      ? detail.rows.map((row) => row.key + "  " + row.value).join("\n")
      : detail.raw,
  );
  let outputLines = $derived(detail.output ? detail.output.replace(/\n$/, "").split("\n") : []);
</script>

{#if argsText}
  <div class="tool-section">
    <div class="tool-label">Args</div>
    <div class="generic-args">
      {#each visible as row, index (index)}
        <div class="generic-arg"><span class="generic-key">{row.key}</span><span class="generic-value">{row.value}</span></div>
      {/each}
      {#if !detail.rows.length}
        <div class="generic-arg"><span class="generic-value">{detail.raw}</span></div>
      {/if}
    </div>
    {#if hidden > 0}
      <button
        type="button"
        class="tool-more"
        aria-expanded={showArgs}
        onclick={() => (showArgs = !showArgs)}
      >{showArgs ? "Show less" : "Show " + hidden + " more args"}</button>
    {/if}
  </div>
{/if}
{#if outputLines.length > 0}
  <div class="tool-section">
    <ToolOutput
      lines={outputLines}
      limit={OUTPUT_LIMIT}
      tone={status === "err" ? "error" : ""}
      label="Output"
    />
  </div>
{/if}
