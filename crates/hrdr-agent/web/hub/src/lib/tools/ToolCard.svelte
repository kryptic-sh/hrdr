<script>
  // One tool call's hub card: the shared anatomy every tool has — status mark,
  // icon and name, a one-line target, meta chips, the ok/error badge and a
  // chevron that opens the family body — over the view model `toolView` built
  // from the core's tool entry.
  import CopyButton from "./CopyButton.svelte";
  import ToolBody from "./ToolBody.svelte";
  import { toolView } from "./view.js";

  let { item } = $props();

  let view = $derived(toolView(item));
  let status = $derived(item.status || "running");
  let statusText = $derived(
    status === "running" ? "running" : status === "ok" ? "ok" : "error",
  );
</script>

<details class="tool-card" data-tool={view.family}>
  <summary class="tool-head">
    <span class="tool-summary-line">
      <span class="tool-icon" aria-hidden="true">{view.icon}</span>
      <span class="tool-name">{item.name || "tool"}</span>
      {#if view.headline}
        <span class="tool-headline">{view.headline}</span>
      {/if}
      {#each view.chips as chip, index (index)}
        <span class={"tool-chip chip-" + chip.kind}>{chip.text}</span>
      {/each}
      <span class={"tool-badge " + status}>{statusText}</span>
    </span>
    {#if view.errorTail}
      <span class="tool-error-tail">{view.errorTail}</span>
    {/if}
  </summary>
  <ToolBody {view} {status} />
  {#if view.copy}
    <div class="tool-actions">
      <CopyButton text={view.copy} />
    </div>
  {/if}
</details>
