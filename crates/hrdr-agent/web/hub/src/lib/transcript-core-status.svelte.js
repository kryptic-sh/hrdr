// The shared transcript core's load state: main.js boots the loader and records
// the outcome here, and App.svelte renders a failure in the page. A core that
// cannot load is shown, never silently swallowed.

export const transcriptCoreStatus = $state({ state: "loading", error: "" });

/** The shared transcript core loaded and installed its code highlighter. */
export function markTranscriptCoreReady() {
  transcriptCoreStatus.state = "ready";
  transcriptCoreStatus.error = "";
}

/** The shared transcript core could not load; `message` says why. */
export function markTranscriptCoreFailed(message) {
  transcriptCoreStatus.state = "failed";
  transcriptCoreStatus.error = String(message ?? "");
}
