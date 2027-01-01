<script>
  // The `grep` / `find` card body: the search scope, then matches grouped by
  // file (each group collapsible) or the paths `find` matched. A failed call
  // shows its error text instead, rather than an empty "no matches" state.
  import FailureText from "./FailureText.svelte";
  import ToolOutput from "./ToolOutput.svelte";

  let { detail, status = "ok", failure = "" } = $props();

  let collapsed = $state({});

  function toggle(path) {
    collapsed = { ...collapsed, [path]: !collapsed[path] };
  }
</script>

{#if detail.kind === "grep"}
  <div class="tool-section">
    <div class="tool-label">Matches</div>
    {#if status === "err"}
      <FailureText text={failure} fallback="search failed" />
    {:else}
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
            {#each group.rows as row, at (at)}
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
    {/if}
  </div>
{:else}
  <div class="tool-section">
    <div class="tool-label">Files</div>
    {#if status === "err"}
      <FailureText text={failure} fallback="search failed" />
    {:else if detail.paths.length > 0}
      <ToolOutput lines={detail.paths} limit={20} />
    {:else}
      <div class="tool-empty">no files matched</div>
    {/if}
  </div>
{/if}
