<script>
  // The session's open ask queue, drawn above the composer: every question the
  // node still holds open, in the order they arrived, each one answerable from
  // here — the hub's answer to the TUI's ask page and its open count.
  //
  // The queue is the node's snapshot (`ask_queue`), not the transcript's ask
  // cards: a card records where a question was asked and what became of it,
  // while this is what is still waiting for an answer right now. Where the page
  // cannot answer — a session whose node is offline, or a view-only sub-agent —
  // the queue still shows what is open and says plainly that it cannot be
  // answered here, instead of offering buttons the hub would refuse.
  import { askQueueHead } from "./ask-queue.js";

  let { asks, answerable, cannotAnswer, pending, onAskReply } = $props();
</script>

{#if asks.length > 0}
  <section id="ask-queue" class="ask-queue" aria-label="Open questions">
    <div class="ask-queue-head">{askQueueHead(asks.length)}</div>
    {#each asks as ask (ask.requestId)}
      <div class="ask-queue-entry" data-request-id={ask.requestId}>
        <div class="ask-queue-question">{ask.question}</div>
        {#if answerable}
          <div class="ask-queue-actions">
            {#each ask.options as option, idx (idx)}
              <button
                type="button"
                class="btn"
                disabled={pending[ask.requestId] === true}
                onclick={() => onAskReply(ask.requestId, idx, false, null)}
              >{String(idx + 1)}. {String(option)}</button>
            {/each}
            <button
              type="button"
              class="btn"
              disabled={pending[ask.requestId] === true}
              onclick={() => onAskReply(ask.requestId, null, true, null)}
            >Chat about it</button>
            <button
              type="button"
              class="btn"
              disabled={pending[ask.requestId] === true}
              onclick={() => onAskReply(ask.requestId, null, false, null)}
            >Dismiss</button>
          </div>
        {:else}
          <div class="ask-queue-note">{cannotAnswer}</div>
        {/if}
      </div>
    {/each}
  </section>
{/if}
