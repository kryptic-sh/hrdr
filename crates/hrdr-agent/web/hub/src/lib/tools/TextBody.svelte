<script>
  // The text-shaped cards: a goal and its state, an `agent` call's prompt and
  // report, a memory tool's body or outcome, and an `ask` call's question.
  import ToolOutput from "./ToolOutput.svelte";

  let { family, detail, status } = $props();

  const RESULT_LIMIT = 20;
  const PROMPT_PREVIEW_CHARS = 200;

  let showPrompt = $state(false);
  // Clipped by code point, so a preview never splits a surrogate pair.
  let promptChars = $derived(Array.from(detail.prompt ?? ""));
  let promptPreview = $derived(
    promptChars.slice(0, PROMPT_PREVIEW_CHARS).join(""),
  );
  let promptClipped = $derived(promptChars.length > PROMPT_PREVIEW_CHARS);
</script>

{#if family === "goal"}
  <div class="tool-section">
    <div class="tool-label">Goal</div>
    {#if detail.content}
      <div class="goal-text">{detail.content}</div>
    {:else if !detail.note}
      <div class="tool-empty">no goal</div>
    {/if}
    {#if detail.reason}
      <div class="goal-reason">{detail.reason}</div>
    {/if}
    {#if detail.note === "no goal"}
      <div class="tool-empty">no goal set</div>
    {/if}
  </div>
{:else if family === "agent"}
  <div class="tool-section">
    <div class="tool-label">Prompt</div>
    {#if detail.prompt}
      <div class="agent-prompt">{showPrompt ? detail.prompt : promptPreview}</div>
      {#if promptClipped}
        <button
          type="button"
          class="tool-more"
          aria-expanded={showPrompt}
          onclick={() => (showPrompt = !showPrompt)}
        >{showPrompt ? "Show less" : "Show the whole prompt"}</button>
      {/if}
    {:else}
      <div class="tool-empty">no prompt</div>
    {/if}
    {#if detail.cwd}
      <div class="tool-note">cwd {detail.cwd}</div>
    {/if}
  </div>
  {#if detail.result.trim()}
    <div class="tool-section">
      <ToolOutput
        lines={detail.result.split("\n")}
        limit={RESULT_LIMIT}
        tone={status === "err" ? "error" : ""}
        label="Report"
      />
    </div>
  {/if}
{:else if family === "memory"}
  <div class="tool-section">
    <div class="tool-label">Memory</div>
    {#if detail.description}
      <div class="memory-description">{detail.description}</div>
    {/if}
    {#if detail.body}
      <ToolOutput lines={detail.body.split("\n")} limit={RESULT_LIMIT} label="Body" />
    {:else if detail.result.trim()}
      <ToolOutput
        lines={detail.result.split("\n")}
        limit={RESULT_LIMIT}
        tone={status === "err" ? "error" : ""}
      />
    {:else}
      <div class="tool-empty">no content</div>
    {/if}
  </div>
{:else if family === "ask"}
  <div class="tool-section tool-question">
    <div class="tool-label">Question</div>
    <div class="tool-question-text">{detail.question || "no question"}</div>
    {#if detail.options.length > 0}
      <ul class="tool-options">
        {#each detail.options as option, index (index)}
          <li class="tool-option">{String(index + 1)}. {option}</li>
        {/each}
      </ul>
    {/if}
  </div>
{/if}
