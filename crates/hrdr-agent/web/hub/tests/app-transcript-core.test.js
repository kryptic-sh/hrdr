import { render } from "@testing-library/svelte";
import { afterEach, describe, expect, it } from "vitest";
import App from "../src/App.svelte";
import {
  markTranscriptCoreFailed,
  markTranscriptCoreReady,
  transcriptCoreStatus,
} from "../src/lib/transcript-core-status.svelte.js";
import { Transcript } from "../wasm/transcript_core.js";
import {
  authResponse,
  capturePollTimer,
  installFetch,
  jsonResponse,
  makeSession,
  sseFrame,
  sseResponse,
} from "./helpers.js";

function installEmptyHub() {
  installFetch((path) => {
    if (path === "/api/auth") return authResponse("bearer");
    if (path === "/api/sessions") return jsonResponse([]);
    throw new Error("unexpected fetch " + path);
  });
}

describe("shared transcript core status in the app", () => {
  afterEach(() => {
    // The rest of the app's tests boot the real core, as setup.js does.
    markTranscriptCoreReady({ Transcript });
  });

  it("shows a core load failure as an alert banner and marks the app failed", () => {
    capturePollTimer();
    installEmptyHub();
    const message =
      "The shared transcript core failed to load: could not fetch " +
      "/assets/transcript_core_bg-abc123.wasm (HTTP 404)";
    markTranscriptCoreFailed(message);

    render(App);

    const banner = document.querySelector("#transcript-core-error");
    expect(banner).not.toBeNull();
    expect(banner).toHaveAttribute("role", "alert");
    expect(banner).toHaveTextContent(message);
    expect(document.querySelector(".app")).toHaveAttribute(
      "data-transcript-core",
      "failed",
    );
  });

  it("shows no failure banner while loading or once the core is ready", () => {
    capturePollTimer();
    installEmptyHub();

    transcriptCoreStatus.state = "loading";
    const loading = render(App);
    expect(document.querySelector("#transcript-core-error")).toBeNull();
    expect(document.querySelector(".app")).toHaveAttribute(
      "data-transcript-core",
      "loading",
    );
    loading.unmount();

    markTranscriptCoreReady({ Transcript });
    render(App);
    expect(document.querySelector("#transcript-core-error")).toBeNull();
    expect(document.querySelector(".app")).toHaveAttribute(
      "data-transcript-core",
      "ready",
    );
  });

  it("renders no transcript when the core failed: the banner is the whole answer", () => {
    capturePollTimer();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") {
        return sseResponse([
          sseFrame(1, "text_delta", { text: "cannot be folded" }),
          sseFrame(2, "tool_start", { id: "c1", name: "read", args: "{}" }),
        ]);
      }
      throw new Error("unexpected fetch " + path);
    });
    markTranscriptCoreFailed(
      "The shared transcript core failed to load: the WebAssembly module failed to compile",
    );

    render(App);

    expect(document.querySelector("#transcript-core-error")).toHaveTextContent(
      "failed to compile",
    );
    expect(document.querySelector(".app")).toHaveAttribute(
      "data-transcript-core",
      "failed",
    );
    // There is no JavaScript stand-in for the core: nothing is folded here.
    expect(document.querySelector(".transcript-item")).toBeNull();
    expect(document.querySelector(".msg-assistant")).toBeNull();
    expect(document.querySelector(".tool-card")).toBeNull();
  });
});
