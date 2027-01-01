<script>
  import ActivitySection from "./ActivitySection.svelte";
  import MarkdownText from "./MarkdownText.svelte";
  import ToolCard from "./tools/ToolCard.svelte";

  let {
    item,
    onAskReply,
    onToggleActivity = () => {},
    streaming = false,
  } = $props();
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
  <ToolCard {item} />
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
