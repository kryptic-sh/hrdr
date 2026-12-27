<script>
  import MarkdownText from "./MarkdownText.svelte";

  let { item, onAskReply, streaming = false } = $props();
</script>

{#if item.type === "turn-divider"}
  <div class="turn-divider">{item.text}</div>
{:else if item.type === "assistant"}
  <div class="msg-assistant">
    <MarkdownText text={item.text} {streaming} entryKey={item.id} />
  </div>
{:else if item.type === "reasoning"}
  <details class="reasoning-card">
    <summary>Reasoning</summary>
    <div class="reasoning-body">
      <MarkdownText text={item.text} {streaming} entryKey={item.id} />
    </div>
  </details>
{:else if item.type === "tool"}
  <div class="tool-card">
    <div class="tool-head">
      <span class="tool-name">{item.name || "tool"}</span>
      {#if item.headline}
        <span class="tool-headline">{item.headline}</span>
      {/if}
      <span class={"tool-badge " + item.status}>
        {item.status === "running" ? "running" : item.status === "ok" ? "ok" : "error"}
      </span>
    </div>
    {#if item.args !== null && item.args !== undefined}
      {#if item.headline}
        <details class="tool-section tool-args">
          <summary class="tool-label">Args</summary>
          <pre class="tool-pre">{item.args}</pre>
        </details>
      {:else}
        <div class="tool-section">
          <div class="tool-label">Args</div>
          <pre class="tool-pre">{item.args}</pre>
        </div>
      {/if}
    {/if}
    {#if item.output !== null && item.output !== undefined}
      <div class="tool-section">
        <div class="tool-label">Output</div>
        <pre class="tool-pre">{item.output}</pre>
      </div>
    {/if}
    {#if item.result !== null && item.result !== undefined}
      <div class="tool-section">
        <div class="tool-label">Result</div>
        <pre class="tool-pre">{item.result}</pre>
      </div>
    {/if}
  </div>
{:else if item.type === "ask"}
  <div class="interactive-card">
    <div class="interactive-title">Question</div>
    <div class="interactive-question">{item.question}</div>
    <div class="interactive-actions">
      {#each item.options as optText, idx (idx)}
        <button
          type="button"
          class="btn"
          disabled={item.pending || item.outcome}
          onclick={() => onAskReply(item.requestId, idx, false, item.id)}
        >{String(idx + 1)}. {String(optText)}</button>
      {/each}
      <button
        type="button"
        class="btn btn-primary"
        disabled={item.pending || item.outcome}
        onclick={() => onAskReply(item.requestId, null, true, item.id)}
      >Chat about it</button>
    </div>
    <div class="interactive-status">{item.status}</div>
  </div>
{:else if item.type === "usage"}
  <div class="usage-pill">{item.text}</div>
{:else if item.type === "user"}
  <div class="msg-user">
    <MarkdownText text={item.text} {streaming} entryKey={item.id} />
    {#if item.commandNote}
      <div class="command-note">{item.commandNote}</div>
    {/if}
  </div>
{:else if item.type === "error"}
  <div class="error-card">
    <MarkdownText text={item.text} {streaming} entryKey={item.id} />
  </div>
{:else if item.type === "transcript-notice"}
  <div class="notice-card" data-kind={item.noticeKind}>{item.text}</div>
{:else if item.type === "notice"}
  <div class="notice-card">
    <MarkdownText text={item.text} {streaming} entryKey={item.id} />
  </div>
{/if}
