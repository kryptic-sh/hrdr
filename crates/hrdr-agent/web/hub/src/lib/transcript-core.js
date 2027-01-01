// Loads the shared Rust transcript core (`hrdr-transcript-wasm`) into the hub
// PWA and installs its code highlighter.
//
// `wasm/transcript_core.js` is the wasm-bindgen glue and
// `wasm/transcript_core_bg.wasm` the module; both are imported as URLs so Vite
// emits them into `dist/assets/` under content-hashed names, which is what the
// immutable `/assets/*` cache policy and the service-worker precache need.
// This module is the only loader: a load, fetch or compile failure rejects with
// a `TranscriptCoreLoadError` naming the stage, and the PWA renders that
// failure — there is no JavaScript stand-in for the core.

import transcriptCoreGlueUrl from "../../wasm/transcript_core.js?url&no-inline";
import transcriptCoreWasmUrl from "../../wasm/transcript_core_bg.wasm?url&no-inline";
import { setCodeHighlighter } from "./highlight.js";

/** A stage of loading the shared transcript core. */
export const TRANSCRIPT_CORE_STAGE = Object.freeze({
  MODULE: "module",
  FETCH: "fetch",
  COMPILE: "compile",
});

/** A failure to load, fetch or compile the shared transcript core. */
export class TranscriptCoreLoadError extends Error {
  constructor(stage, message, options) {
    super(message, options);
    this.name = "TranscriptCoreLoadError";
    /** One of `TRANSCRIPT_CORE_STAGE`: where the load failed. */
    this.stage = stage;
  }
}

function detail(err) {
  return err instanceof Error ? err.message : String(err);
}

/**
 * Load the shared transcript core and install its code highlighter, resolving
 * to `{ Transcript, highlight_code }` once the wasm module is instantiated.
 *
 * Rejects with a `TranscriptCoreLoadError` naming the stage that failed: the
 * glue module did not load or lacks its exports (`module`), the wasm module
 * could not be fetched or the server refused it (`fetch`), or it failed to
 * compile or instantiate (`compile`). The highlighter is installed only after
 * a successful instantiation.
 *
 * `glueUrl`, `wasmUrl`, `importModule` and `fetchModule` are injectable so the
 * failure paths can be tested; the defaults load the built assets.
 */
export async function loadTranscriptCore({
  glueUrl = transcriptCoreGlueUrl,
  wasmUrl = transcriptCoreWasmUrl,
  importModule = (url) => import(/* @vite-ignore */ url),
  fetchModule = (url) => fetch(url),
} = {}) {
  let glue;
  try {
    glue = await importModule(glueUrl);
  } catch (err) {
    throw new TranscriptCoreLoadError(
      TRANSCRIPT_CORE_STAGE.MODULE,
      `The shared transcript core failed to load: could not load the module script (${detail(err)})`,
      { cause: err },
    );
  }
  if (
    typeof glue?.default !== "function" ||
    typeof glue?.highlight_code !== "function"
  ) {
    throw new TranscriptCoreLoadError(
      TRANSCRIPT_CORE_STAGE.MODULE,
      `The shared transcript core failed to load: ${glueUrl} does not export its initializer and code highlighter`,
    );
  }

  let response;
  try {
    response = await fetchModule(wasmUrl);
  } catch (err) {
    throw new TranscriptCoreLoadError(
      TRANSCRIPT_CORE_STAGE.FETCH,
      `The shared transcript core failed to load: could not fetch ${wasmUrl} (${detail(err)})`,
      { cause: err },
    );
  }
  if (!response || !response.ok) {
    throw new TranscriptCoreLoadError(
      TRANSCRIPT_CORE_STAGE.FETCH,
      `The shared transcript core failed to load: could not fetch ${wasmUrl} (HTTP ${response ? response.status : "no response"})`,
    );
  }

  try {
    await glue.default({ module_or_path: response });
  } catch (err) {
    throw new TranscriptCoreLoadError(
      TRANSCRIPT_CORE_STAGE.COMPILE,
      `The shared transcript core failed to load: the WebAssembly module failed to compile (${detail(err)})`,
      { cause: err },
    );
  }

  setCodeHighlighter(glue.highlight_code);
  return {
    Transcript: glue.Transcript,
    highlight_code: glue.highlight_code,
  };
}
