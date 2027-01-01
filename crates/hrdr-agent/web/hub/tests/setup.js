import "@testing-library/jest-dom/vitest";
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { cleanup } from "@testing-library/svelte";
import { afterEach, vi } from "vitest";
import {
  buildClearAuthCookie,
  cookieSecureForProtocol,
} from "../src/lib/auth-cookie.js";
import { initSync, Transcript } from "../wasm/transcript_core.js";
import { markTranscriptCoreReady } from "../src/lib/transcript-core-status.svelte.js";

// The PWA folds its transcript through the shared core, so every test boots the
// same checked-in module the page loads, instantiated from its bytes.
const WASM_PATH = path.join(
  path.dirname(path.dirname(fileURLToPath(import.meta.url))),
  "wasm",
  "transcript_core_bg.wasm",
);
initSync({ module: new WebAssembly.Module(readFileSync(WASM_PATH)) });
markTranscriptCoreReady({ Transcript });

afterEach(() => {
  if (typeof window !== "undefined") {
    cleanup();
    window.sessionStorage.clear();
    window.localStorage.clear();
    // The app keeps the selected session in the URL, so a test's selection
    // must not leak into the next one.
    window.history.replaceState(null, "", "/");
    document.cookie = buildClearAuthCookie({
      secure: cookieSecureForProtocol(window.location.protocol),
    });
  }
  vi.unstubAllGlobals();
});
