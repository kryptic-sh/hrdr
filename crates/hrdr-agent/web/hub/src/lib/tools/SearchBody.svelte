<script>
  // The `grep` / `find` card body: the search scope, then matches grouped by
  // file (each group collapsible) or the paths `find` matched.
  import ToolOutput from "./ToolOutput.svelte";

  let { detail } = $props();

  let collapsed = $state({});

  function toggle(path) {
    collapsed = { ...collapsed, [path]: !collapsed[path] };
  }
</script>

{#if detail.kind === "grep"}
  <div class="tool-section">
    <div class="tool-label">Matches</div>
    {#if detail.groups.length === 0}
      <div class="tool-empty">no matches</div>
    {/if}
    {#each detail.groups as group, index (index)}
      <div class="match-group">
        <button
          type="button"
          class="match-file"
          aria-expanded={!collapsed[group.path]}
          onclick={() => toggle(group.path)}
        >{group.path} <span class="match-count">{group.count}</span></button>
        {#if !collapsed[group.path]}
          {#each group.rows as row (row.line)}
            <div class={"match-row match-row-" + row.kind}>
              <span class="match-line">{row.line}</span>
              <span class="match-text">{row.text}</span>
            </div>
          {/each}
        {/if}
      </div>
    {/each}
    {#if detail.notes.length > 0}
      <div class="tool-note">{detail.notes.join("\n")}</div>
    {/if}
  </div>
{:else}
  <div class="tool-section">
    <div class="tool-label">Files</div>
    {#if detail.paths.length > 0}
      <ToolOutput lines={detail.paths} limit={20} />
    {:else}
      <div class="tool-empty">no files matched</div>
    {/if}
  </div>
{/if}
