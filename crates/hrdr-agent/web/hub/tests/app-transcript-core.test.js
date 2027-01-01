import { render } from "@testing-library/svelte";
import { afterEach, describe, expect, it } from "vitest";
import App from "../src/App.svelte";
import {
  markTranscriptCoreFailed,
  markTranscriptCoreReady,
  transcriptCoreStatus,
} from "../src/lib/transcript-core-status.svelte.js";
import {
  authResponse,
  capturePollTimer,
  installFetch,
  jsonResponse,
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
    transcriptCoreStatus.state = "loading";
    transcriptCoreStatus.error = "";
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

    markTranscriptCoreReady();
    render(App);
    expect(document.querySelector("#transcript-core-error")).toBeNull();
    expect(document.querySelector(".app")).toHaveAttribute(
      "data-transcript-core",
      "ready",
    );
  });
});
