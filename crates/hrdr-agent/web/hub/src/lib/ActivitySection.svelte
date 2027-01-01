<script>
  // One activity section from the shared transcript core: the core's collapsed
  // summary line over the run of thinking blocks and tool calls, and the
  // section's member entries drawn by `TranscriptItem`. Which entries belong to
  // the section, their order and the summary line are the core's; the PWA keeps
  // only whether the reader has this section listed and each member's own
  // body, which is the browser's `<details>` state. A section arrives collapsed
  // — the summary line alone — and the summary button lists its members, the
  // way the TUI's summary walks its section's states.
  import TranscriptItem from "./TranscriptItem.svelte";

  let { item, onAskReply, onToggleActivity } = $props();
</script>

<section class="activity-section" data-section-head={item.sectionHead}>
  <button
    type="button"
    class="activity-summary"
    aria-expanded={item.listed ? "true" : "false"}
    onclick={() => onToggleActivity(item.sectionHead)}
  >{item.summaryText}</button>
  {#if item.listed}
    <div class="activity-members">
      {#each item.members as member (member.id)}
        <div class="activity-member" data-item-id={member.id}>
          <TranscriptItem
            item={member}
            {onAskReply}
            streaming={member.streaming === true}
          />
        </div>
      {/each}
    </div>
  {/if}
</section>
