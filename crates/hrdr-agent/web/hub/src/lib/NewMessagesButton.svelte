<script>
  // The round "↓ New" button above the composer: shown while the reader is
  // scrolled up and something new arrived below, gone once they are back at
  // the bottom or scroll down themselves. The status line says the same to a
  // screen reader, politely; the region stays in the page and only its text
  // comes and goes, since a live region added with its text may not be read.
  // A button that goes away while it has the focus hands it on to the
  // transcript, so that it does not fall back to the page's start.
  let { visible = false, onJump = () => {}, transcript = null } = $props();
  let button = $state(null);

  // Before the page updates: the button is still there to ask about.
  $effect.pre(() => {
    if (!visible && button && document.activeElement === button && transcript) {
      transcript.focus({ preventScroll: true });
    }
  });
</script>

<div class="new-messages-status" role="status">
  {visible ? "New messages below" : ""}
</div>

{#if visible}
  <button
    bind:this={button}
    type="button"
    class="new-messages-btn"
    aria-label="Jump to new messages"
    onclick={onJump}
  >↓ New</button>
{/if}
