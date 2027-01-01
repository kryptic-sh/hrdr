// The shared transcript core's load state: main.js boots the loader and records
// the outcome here, and App.svelte renders a failure in the page. A core that
// cannot load is shown, never silently swallowed.

export const transcriptCoreStatus = $state({
  state: "loading",
  error: "",
  core: null,
});

/**
 * The shared transcript core loaded and installed its code highlighter;
 * `core` is what the loader resolved to (`{ Transcript, highlight_code }`),
 * which the app folds its transcript through.
 */
export function markTranscriptCoreReady(core = null) {
  transcriptCoreStatus.state = "ready";
  transcriptCoreStatus.error = "";
  transcriptCoreStatus.core = core;
}

/** The shared transcript core could not load; `message` says why. */
export function markTranscriptCoreFailed(message) {
  transcriptCoreStatus.state = "failed";
  transcriptCoreStatus.error = String(message ?? "");
  transcriptCoreStatus.core = null;
}
