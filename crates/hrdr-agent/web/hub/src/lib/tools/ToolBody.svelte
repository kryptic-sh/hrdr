<script>
  // Which body draws one tool call: the family its view model named, over the
  // detail that view model parsed, plus the call's own error text when it
  // failed.
  import DiffBody from "./DiffBody.svelte";
  import DirBody from "./DirBody.svelte";
  import GenericBody from "./GenericBody.svelte";
  import GitBody from "./GitBody.svelte";
  import ReadBody from "./ReadBody.svelte";
  import SearchBody from "./SearchBody.svelte";
  import ShellBody from "./ShellBody.svelte";
  import TextBody from "./TextBody.svelte";
  import TodoBody from "./TodoBody.svelte";
  import WebBody from "./WebBody.svelte";
  import WriteBody from "./WriteBody.svelte";

  let { view, status } = $props();
</script>

{#if view.family === "shell"}
  <ShellBody detail={view.detail} {status} />
{:else if view.family === "read"}
  <ReadBody detail={view.detail} {status} failure={view.failure} />
{:else if view.family === "write"}
  <WriteBody detail={view.detail} {status} />
{:else if view.family === "edit" || view.family === "replace"}
  <DiffBody detail={view.detail} {status} />
{:else if view.family === "grep" || view.family === "find"}
  <SearchBody detail={view.detail} {status} failure={view.failure} />
{:else if view.family === "dir"}
  <DirBody detail={view.detail} {status} failure={view.failure} />
{:else if view.family === "git"}
  <GitBody detail={view.detail} {status} />
{:else if view.family === "todo"}
  <TodoBody detail={view.detail} {status} failure={view.failure} />
{:else if view.family === "fetch" || view.family === "search"}
  <WebBody
    family={view.family}
    detail={view.detail}
    {status}
    failure={view.failure}
  />
{:else if view.family === "goal" || view.family === "agent" || view.family === "memory" || view.family === "ask"}
  <TextBody
    family={view.family}
    detail={view.detail}
    {status}
    failure={view.failure}
  />
{:else}
  <GenericBody detail={view.detail} {status} />
{/if}
