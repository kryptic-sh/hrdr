<script>
  // The `ls` / `tree` card body: a compact entry list for `ls`, an indented
  // tree for `tree`, both marked by kind and both bounded. A failed call shows
  // its error text instead of drawing the error as entries.
  import FailureText from "./FailureText.svelte";

  let { detail, status = "ok", failure = "" } = $props();

  const TREE_LIMIT = 60;

  let showAll = $state(false);
  let rows = $derived(detail.rows);
  let visible = $derived(
    detail.kind === "tree" && !showAll ? rows.slice(0, TREE_LIMIT) : rows,
  );
  let hidden = $derived(detail.kind === "tree" ? Math.max(0, rows.length - TREE_LIMIT) : 0);

  const MARKS = { dir: "▸", file: "·", link: "↗", note: "…" };
</script>

<div class="tool-section">
  <div class="tool-label">{detail.kind === "tree" ? "Tree" : "Entries"}</div>
  {#if status === "err"}
    <FailureText text={failure} fallback="listing failed" />
  {:else}
    {#if detail.kind === "tree" && detail.root}
      <div class="dir-root">{detail.root}</div>
    {/if}
    <div class={"dir-list dir-" + detail.kind}>
      {#each visible as row, index (index)}
        <div class={"dir-row dir-" + row.kind} style={"--depth: " + row.depth}>
          <span class="dir-mark" aria-hidden="true">{MARKS[row.kind] ?? "·"}</span>
          <span class="dir-name">{row.name}</span>
        </div>
      {/each}
    </div>
    {#if hidden > 0}
      <button
        type="button"
        class="tool-more"
        aria-expanded={showAll}
        onclick={() => (showAll = !showAll)}
      >{showAll ? "Show less" : "Show " + hidden + " more entries"}</button>
    {/if}
  {/if}
</div>
