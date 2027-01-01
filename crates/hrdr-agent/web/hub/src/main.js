import { mount } from "svelte";
import App from "./App.svelte";
import "./app.css";
import { loadTranscriptCore } from "./lib/transcript-core.js";
import {
  markTranscriptCoreFailed,
  markTranscriptCoreReady,
} from "./lib/transcript-core-status.svelte.js";

// The core loads alongside the UI rather than blocking the first paint; a
// failure is recorded for App to show and logged, never hidden.
loadTranscriptCore().then(
  (core) => {
    markTranscriptCoreReady(core);
  },
  (err) => {
    markTranscriptCoreFailed(err?.message ?? String(err));
    console.error("hrdr hub: shared transcript core failed to load", err);
  },
);

mount(App, { target: document.getElementById("app") });
