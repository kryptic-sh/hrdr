<script>
  // The `git` card body: `status --short` as staged/unstaged/untracked groups,
  // `log` as commit rows, a `diff` as the coloured patch, and the tool's plain
  // output for anything else — a status whose output held no change rows (a
  // `## main...origin/main` header alone, a refusal) or a call that failed.
  import ToolOutput from "./ToolOutput.svelte";

  let { detail, status } = $props();

  const OUTPUT_LIMIT = 24;
  const DIFF_LIMIT = 200;

  let showDiff = $state(false);
  let groups = $derived(detail.status);
  let statusRows = $derived(
    groups
      ? groups.staged.length + groups.unstaged.length + groups.untracked.length
      : 0,
  );
  let visibleDiff = $derived(
    detail.diff
      ? showDiff
        ? detail.diff.lines
        : detail.diff.lines.slice(0, DIFF_LIMIT)
      : [],
  );
  let hiddenDiff = $derived(
    Math.max(0, (detail.diff?.lines.length ?? 0) - DIFF_LIMIT),
  );
</script>

{#if groups && status === "ok" && statusRows > 0}
  <div class="tool-section">
    <div class="tool-label">Status</div>
    {#if groups.staged.length > 0}
      <div class="git-group git-staged">
        <div class="git-group-label">Staged</div>
        {#each groups.staged as row, index (index)}
          <div class="git-row"><span class="git-code">{row.code}</span><span class="git-path">{row.path}</span></div>
        {/each}
      </div>
    {/if}
    {#if groups.unstaged.length > 0}
      <div class="git-group git-unstaged">
        <div class="git-group-label">Unstaged</div>
        {#each groups.unstaged as row, index (index)}
          <div class="git-row"><span class="git-code">{row.code}</span><span class="git-path">{row.path}</span></div>
        {/each}
      </div>
    {/if}
    {#if groups.untracked.length > 0}
      <div class="git-group git-untracked">
        <div class="git-group-label">Untracked</div>
        {#each groups.untracked as row, index (index)}
          <div class="git-row"><span class="git-code">{row.code}</span><span class="git-path">{row.path}</span></div>
        {/each}
      </div>
    {/if}
    {#if groups.other.length > 0}
      <div class="tool-note">{groups.other.join("\n")}</div>
    {/if}
  </div>
{:else if detail.commits.length > 0 && status === "ok"}
  <div class="tool-section">
    <div class="tool-label">Commits</div>
    {#each detail.commits as commit, index (index)}
      <div class="git-commit">
        <span class="git-sha">{commit.sha.slice(0, 7)}</span>
        <span class="git-subject">{commit.subject}</span>
        {#if commit.author}<span class="git-author">{commit.author}</span>{/if}
      </div>
    {/each}
  </div>
{:else if detail.diff && status === "ok"}
  <div class="tool-section">
    <div class="tool-label">Diff</div>
    <pre class="tool-pre tool-diff">{#each visibleDiff as line, index (index)}<span class={"diff-line diff-" + line.kind}>{line.text}</span>{/each}</pre>
    {#if hiddenDiff > 0}
      <button
        type="button"
        class="tool-more"
        aria-expanded={showDiff}
        onclick={() => (showDiff = !showDiff)}
      >{showDiff ? "Show less" : "Show " + hiddenDiff + " more lines"}</button>
    {/if}
  </div>
{:else if detail.output.trim()}
  <div class="tool-section">
    <ToolOutput
      lines={detail.lines}
      limit={OUTPUT_LIMIT}
      tone={status === "err" ? "error" : ""}
      label="Output"
    />
  </div>
{:else if groups}
  <div class="tool-section">
    <div class="tool-label">Status</div>
    <div class="tool-empty">working tree clean</div>
  </div>
{:else}
  <div class="tool-section"><div class="tool-empty">no output</div></div>
{/if}
