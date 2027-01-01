import { render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import App from "../src/App.svelte";
import {
  authResponse,
  capturePollTimer,
  hangingStreamResponse,
  installFetch,
  jsonResponse,
  makeSession,
  storeAuthToken,
} from "./helpers.js";

// A fetch Response stand-in reporting `version` in X-Hrdr-Version, or no such
// header when `version` is null.
function hubVersioned(response, version) {
  return Object.assign({}, response, {
    headers: {
      get(name) {
        return name.toLowerCase() === "x-hrdr-version" ? (version ?? null) : null;
      },
    },
  });
}

function banner() {
  return document.querySelector("#hub-update-banner");
}

describe("hub update banner", () => {
  it("shows the banner when a later hub response reports a different build", async () => {
    storeAuthToken("stored-token");
    const pollTimer = capturePollTimer();
    let version = "0.39.0+aaaaaaa";
    installFetch((path) => {
      if (path === "/api/auth") return hubVersioned(authResponse("bearer"), version);
      if (path === "/api/sessions") {
        return hubVersioned(jsonResponse([makeSession()]), version);
      }
      if (path === "/api/sessions/hs_a/stream") {
        return hubVersioned(hangingStreamResponse(), version);
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("session a")).toBeInTheDocument());
    await waitFor(() => expect(pollTimer.pollFn).not.toBeNull());
    expect(banner()).toBeNull();

    // The same build on a later poll keeps the banner hidden.
    await pollTimer.pollFn();
    expect(banner()).toBeNull();

    // The hub now answers as a new build.
    version = "0.40.0+bbbbbbb";
    await pollTimer.pollFn();
    await waitFor(() => expect(banner()).not.toBeNull());
    expect(banner()).toHaveTextContent(
      "A new hrdr hub is available (0.39.0+aaaaaaa \u2192 0.40.0+bbbbbbb). Reload to load the new app.",
    );
    expect(screen.getByRole("button", { name: "Reload" })).toBeInTheDocument();

    // A later response from the baseline build does not take the banner away
    // or change the build it names: this tab still runs the baseline build
    // until it reloads.
    version = "0.39.0+aaaaaaa";
    await pollTimer.pollFn();
    expect(banner()).not.toBeNull();
    expect(banner()).toHaveTextContent(
      "A new hrdr hub is available (0.39.0+aaaaaaa \u2192 0.40.0+bbbbbbb). Reload to load the new app.",
    );
  });

  it("shows no banner while the hub keeps reporting the same build", async () => {
    storeAuthToken("stored-token");
    const pollTimer = capturePollTimer();
    installFetch((path) => {
      if (path === "/api/auth") return hubVersioned(authResponse("bearer"), "0.39.0+aaaaaaa");
      if (path === "/api/sessions") {
        return hubVersioned(jsonResponse([makeSession()]), "0.39.0+aaaaaaa");
      }
      if (path === "/api/sessions/hs_a/stream") {
        return hubVersioned(hangingStreamResponse(), "0.39.0+aaaaaaa");
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("session a")).toBeInTheDocument());
    await waitFor(() => expect(pollTimer.pollFn).not.toBeNull());
    await pollTimer.pollFn();
    expect(banner()).toBeNull();
    expect(screen.queryByRole("button", { name: "Reload" })).toBeNull();
  });

  it("shows no banner when the hub sends no version header", async () => {
    storeAuthToken("stored-token");
    const pollTimer = capturePollTimer();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") return hangingStreamResponse();
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("session a")).toBeInTheDocument());
    await waitFor(() => expect(pollTimer.pollFn).not.toBeNull());
    await pollTimer.pollFn();
    expect(banner()).toBeNull();
  });

  it("prints the banner with long commits cut to their short form", async () => {
    storeAuthToken("stored-token");
    const pollTimer = capturePollTimer();
    const baseline = "0.40.0+" + "a".repeat(40);
    const latest = "0.40.0+" + "b".repeat(40);
    let version = baseline;
    installFetch((path) => {
      if (path === "/api/auth") return hubVersioned(authResponse("bearer"), version);
      if (path === "/api/sessions") {
        return hubVersioned(jsonResponse([makeSession()]), version);
      }
      if (path === "/api/sessions/hs_a/stream") {
        return hubVersioned(hangingStreamResponse(), version);
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("session a")).toBeInTheDocument());
    await waitFor(() => expect(pollTimer.pollFn).not.toBeNull());
    expect(banner()).toBeNull();

    version = latest;
    await pollTimer.pollFn();
    await waitFor(() => expect(banner()).not.toBeNull());
    expect(banner()).toHaveTextContent(
      "A new hrdr hub is available (0.40.0+aaaaaaa \u2192 0.40.0+bbbbbbb). Reload to load the new app.",
    );
  });

  it("raises the banner from the stream response alone when it reports a newer build", async () => {
    storeAuthToken("stored-token");
    installFetch((path) => {
      if (path === "/api/auth") return hubVersioned(authResponse("bearer"), "0.39.0+aaaaaaa");
      if (path === "/api/sessions") {
        return hubVersioned(jsonResponse([makeSession()]), "0.39.0+aaaaaaa");
      }
      if (path === "/api/sessions/hs_a/stream") {
        return hubVersioned(hangingStreamResponse(), "0.39.0+fffffff");
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(banner()).not.toBeNull());
    expect(banner()).toHaveTextContent("0.39.0+aaaaaaa \u2192 0.39.0+fffffff");
  });
});
