<script>
  // The `shell` card body: the command line and its output.
  import ToolOutput from "./ToolOutput.svelte";
  import { splitLines } from "./args.js";

  let { detail, status } = $props();

  const OUTPUT_LIMIT = 24;

  let commandLines = $derived(detail.command ? splitLines(detail.command) : []);
  let outputLines = $derived(detail.lines);
</script>

{#if commandLines.length > 0}
  <div class="tool-section">
    <div class="tool-label">Command</div>
    <pre class="tool-terminal">{#each commandLines as line, index (index)}<span class="terminal-line"><span class="terminal-prompt">$</span> {line}</span>{/each}</pre>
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
{:else if status === "running"}
  <div class="tool-section">
    <div class="tool-label">Output</div>
    <div class="tool-empty">running…</div>
  </div>
{/if}
