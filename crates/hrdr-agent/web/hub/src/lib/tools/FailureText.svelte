<script>
  // A failed tool call's own text, in the error colour — what a card body shows
  // instead of an empty state it would otherwise parse out of an error message.
  let { text = "", fallback = "" } = $props();
</script>

<pre class="tool-pre tool-pre-error">{text || fallback}</pre>
