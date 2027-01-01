<script>
  import ActivitySection from "./ActivitySection.svelte";
  import MarkdownText from "./MarkdownText.svelte";
  import {
    toolDiffLines,
    toolErrorTail,
    toolHeadline,
  } from "./tool-display.js";

  let {
    item,
    onAskReply,
    onToggleActivity = () => {},
    streaming = false,
  } = $props();

  let headline = $derived(item.headline || toolHeadline(item.name, item.args));
  let errorTail = $derived(toolErrorTail(item));
  let diff = $derived(toolDiffLines(item));
</script>

{#if item.type === "activity"}
  <ActivitySection {item} {onAskReply} {onToggleActivity} />
{:else if item.type === "turn-divider"}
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
  <details class="tool-card">
    <summary class="tool-head">
      <span class="tool-summary-line">
        <span class="tool-name">{item.name || "tool"}</span>
        {#if headline}
          <span class="tool-headline">{headline}</span>
        {/if}
        <span class={"tool-badge " + item.status}>
          {item.status === "running" ? "running" : item.status === "ok" ? "ok" : "error"}
        </span>
      </span>
      {#if errorTail}
        <span class="tool-error-tail">{errorTail}</span>
      {/if}
    </summary>
    {#if item.args !== null && item.args !== undefined}
      <div class="tool-section">
        <div class="tool-label">Args</div>
        <pre class="tool-pre">{item.args}</pre>
      </div>
    {/if}
    {#if item.name === "shell"}
      {#if item.result}
        <div class="tool-section">
          <div class="tool-label">Output</div>
          <pre class="tool-pre">{item.result}</pre>
        </div>
      {/if}
    {:else}
      {#if diff}
        <div class="tool-section">
          <div class="tool-label">Diff</div>
          <pre class="tool-pre tool-diff">{#each diff as line, index (index)}<span class={"diff-line diff-" + line.kind}>{line.text}</span>{/each}</pre>
        </div>
      {:else if item.result}
        <div class="tool-section">
          <div class="tool-label">Result</div>
          <pre class="tool-pre">{item.result}</pre>
        </div>
      {/if}
    {/if}
  </details>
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
        class="btn"
        disabled={item.pending || item.outcome}
        onclick={() => onAskReply(item.requestId, null, true, item.id)}
      >Chat about it</button>
      <button
        type="button"
        class="btn"
        disabled={item.pending || item.outcome}
        onclick={() => onAskReply(item.requestId, null, false, item.id)}
      >Dismiss</button>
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
{:else if item.type === "queued"}
  <div class={item.user ? "msg-queued queued-user" : "msg-queued queued-notice"}>
    <MarkdownText text={item.text} {streaming} entryKey={item.id} />
    <div class="queued-badge">{item.badge}</div>
  </div>
{:else if item.type === "transcript-notice"}
  <div class="notice-card" data-kind={item.noticeKind}>{item.text}</div>
{:else if item.type === "notice"}
  <div class="notice-card">
    <MarkdownText text={item.text} {streaming} entryKey={item.id} />
  </div>
{/if}
