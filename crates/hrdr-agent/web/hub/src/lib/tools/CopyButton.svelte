<script>
  import { onDestroy } from "svelte";

  // A copy button for one tool card: copies the text the card's view model
  // names (`copy`), falling back to the clipboard's own refusal.
  let { text = "", label = "Copy" } = $props();

  let state = $state("idle");
  let timer = null;

  async function copy() {
    if (!text) {
      return;
    }
    try {
      await navigator.clipboard.writeText(text);
      state = "copied";
    } catch {
      state = "failed";
    }
    if (timer !== null) {
      clearTimeout(timer);
    }
    timer = setTimeout(() => {
      state = "idle";
      timer = null;
    }, 1500);
  }

  onDestroy(() => {
    if (timer !== null) {
      clearTimeout(timer);
    }
  });
</script>

<button
  type="button"
  class="tool-copy"
  disabled={!text}
  onclick={copy}
>{state === "copied" ? "Copied" : state === "failed" ? "Copy failed" : label}</button>
