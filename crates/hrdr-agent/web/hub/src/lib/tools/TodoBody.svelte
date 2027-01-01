<script>
  // The todo-list diff: every item of the list in id order, new items green
  // with a NEW badge, cancelled ones struck through with a − marker, changed
  // ones carrying what changed, and unchanged ones plain. A failed call shows
  // its error text instead of a list parsed out of the refusal.
  import FailureText from "./FailureText.svelte";

  let { detail, status = "ok", failure = "" } = $props();

  const STATUS_ICONS = {
    pending: "○",
    in_progress: "⠋",
    completed: "✓",
    cancelled: "✗",
  };

  const STATE_MARKS = { added: "+", removed: "−", changed: "~", unchanged: " " };
</script>

<div class="tool-section">
  <div class="tool-label">List</div>
  {#if status === "err"}
    <FailureText text={failure} fallback="todo call failed" />
  {:else if detail.empty}
    <div class="tool-empty">{detail.title || "(no todos)"}</div>
  {:else}
    {#if detail.title}
      <div class="todo-title">{detail.title}</div>
    {/if}
    <div class="todo-list">
      {#each detail.rows as row (row.id)}
        <div class={"todo-row todo-" + row.state}>
          <span class="todo-mark" aria-hidden="true">{STATE_MARKS[row.state]}</span>
          <span class="todo-id">#{row.id}</span>
          <span class="todo-status" data-status={row.status} title={row.status}>{STATUS_ICONS[row.status] ?? "○"}</span>
          <span class="todo-content">{row.content}</span>
          {#if row.badge}
            <span class="todo-badge">{row.badge}</span>
          {/if}
          {#if row.waitsOn !== null}
            <span class="todo-chip">waits on #{row.waitsOn}</span>
          {/if}
          {#if row.notes.length > 0}
            <span class="todo-changes">{row.notes.join(" · ")}</span>
          {/if}
        </div>
        {#if row.evidence}
          <div class="todo-evidence">↳ {row.evidence}</div>
        {/if}
      {/each}
    </div>
  {/if}
  {#if detail.notes.length > 0}
    <div class="tool-note">{detail.notes.join("\n")}</div>
  {/if}
</div>
