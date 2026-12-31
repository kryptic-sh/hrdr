import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it, vi } from "vitest";
import App from "../src/App.svelte";
import {
  authResponse,
  capturePollTimer,
  errorResponse,
  hangingStreamResponse,
  installFetch,
  jsonResponse,
  makeSession,
  storeAuthToken,
  storedAuthToken,
} from "./helpers.js";

function sessionButtons() {
  return Array.from(document.querySelectorAll("#session-list .session-item"));
}

function makeList() {
  return [
    makeSession({
      hub_session_id: "hs_a",
      session_id: "sess-a",
      session_name: "alpha",
      machine: "box",
      node_fingerprint: "sha256:" + "a".repeat(64),
      run_state: "idle",
    }),
    makeSession({
      hub_session_id: "hs_b",
      session_id: "sess-b",
      session_name: "beta",
      machine: "box",
      node_fingerprint: "sha256:" + "b".repeat(64),
      run_state: "running",
    }),
  ];
}

function visit(path) {
  window.history.replaceState(null, "", path);
}

describe("hub PWA session in the page URL", () => {
  it("opens the session a deep link names and leaves other params and the hash", async () => {
    capturePollTimer();
    visit("/?session=hs_b&foo=1#chat");
    const streams = [];
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse(makeList());
      if (path.endsWith("/stream")) {
        streams.push(path);
        return hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(streams).toContain("/api/sessions/hs_b/stream"),
    );
    expect(streams).not.toContain("/api/sessions/hs_a/stream");
    expect(sessionButtons()[1]).toHaveClass("active");
    expect(window.location.search).toBe("?session=hs_b&foo=1");
    expect(window.location.hash).toBe("#chat");
  });

  it("rewrites the URL to the fallback session when the deep-linked one is gone", async () => {
    capturePollTimer();
    visit("/?session=hs_gone&foo=1");
    const streams = [];
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse(makeList());
      if (path.endsWith("/stream")) {
        streams.push(path);
        return hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(streams).toContain("/api/sessions/hs_a/stream"),
    );
    expect(sessionButtons()[0]).toHaveClass("active");
    expect(window.location.search).toBe("?session=hs_a&foo=1");
    expect(window.location.href).not.toContain("hs_gone");
  });

  it("drops a malformed session param and shows the default selection", async () => {
    capturePollTimer();
    visit("/?session=hs%20a");
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse(makeList());
      if (path.endsWith("/stream")) return hangingStreamResponse();
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("alpha")).toBeInTheDocument());
    await waitFor(() => expect(window.location.search).toBe("?session=hs_a"));
    expect(sessionButtons()[0]).toHaveClass("active");
  });

  it("clears the session param when no session is left to select", async () => {
    capturePollTimer();
    visit("/?session=hs_a");
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([]);
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(window.location.search).toBe(""));
    expect(window.location.pathname).toBe("/");
  });

  it("replaces the URL on a pick without pushing history, keeping other params and the hash", async () => {
    capturePollTimer();
    visit("/?foo=1#chat");
    const pushSpy = vi.spyOn(window.history, "pushState");
    const replaceSpy = vi.spyOn(window.history, "replaceState");
    const streams = [];
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse(makeList());
      if (path.endsWith("/stream")) {
        streams.push(path);
        return hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(streams).toContain("/api/sessions/hs_a/stream"),
    );
    await waitFor(() => expect(window.location.search).toBe("?foo=1&session=hs_a"));

    await fireEvent.click(sessionButtons()[1]);
    await waitFor(() =>
      expect(window.location.search).toBe("?foo=1&session=hs_b"),
    );
    expect(window.location.hash).toBe("#chat");
    expect(sessionButtons()[1]).toHaveClass("active");
    expect(replaceSpy).toHaveBeenCalled();
    expect(pushSpy).not.toHaveBeenCalled();
  });

  it("clears the session param on sign-out", async () => {
    capturePollTimer();
    storeAuthToken("good-token");
    visit("/?session=hs_b");
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        if ((init.headers || {}).Authorization !== "Bearer good-token") {
          return errorResponse(401);
        }
        return jsonResponse(makeList());
      }
      if (path.endsWith("/stream")) return hangingStreamResponse();
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(sessionButtons()[1]).toHaveClass("active"),
    );
    expect(window.location.search).toBe("?session=hs_b");

    await fireEvent.click(document.querySelector("#signout-btn"));
    await waitFor(() => expect(window.location.search).toBe(""));
    await waitFor(() =>
      expect(
        document.querySelector("#auth-overlay").classList.contains("visible"),
      ).toBe(true),
    );
    expect(storedAuthToken()).toBe("");
  });

  it("does not stream an offline session a deep link names after sign-in", async () => {
    capturePollTimer();
    visit("/?session=hs_off");
    const streams = [];
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        if ((init.headers || {}).Authorization !== "Bearer good-token") {
          return errorResponse(401);
        }
        return jsonResponse([
          makeSession({
            hub_session_id: "hs_off",
            session_id: "sess-off",
            session_name: "offline one",
            connected: false,
          }),
        ]);
      }
      if (path.endsWith("/stream")) {
        streams.push(path);
        return hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(document.querySelector("#auth-overlay").classList.contains("visible")).toBe(
        true,
      ),
    );
    await fireEvent.input(document.querySelector("#auth-token-input"), {
      target: { value: "good-token" },
    });
    await fireEvent.click(document.querySelector("#auth-connect-btn"));
    await waitFor(() =>
      expect(screen.getByText("offline one")).toBeInTheDocument(),
    );
    await waitFor(() =>
      expect(document.querySelector("#stream-badge")).toHaveTextContent("Offline"),
    );
    // A stream started for the offline session would have issued its request by
    // now; let its loop run before asserting none exists.
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(streams).toEqual([]);
    expect(window.location.search).toBe("?session=hs_off");
  });

  it("follows a back or forward move to a URL naming another session", async () => {
    capturePollTimer();
    visit("/");
    const streams = [];
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse(makeList());
      if (path.endsWith("/stream")) {
        streams.push(path);
        return hangingStreamResponse();
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(streams).toContain("/api/sessions/hs_a/stream"),
    );
    await fireEvent.click(sessionButtons()[1]);
    await waitFor(() =>
      expect(window.location.search).toBe("?session=hs_b"),
    );

    visit("/?session=hs_a");
    window.dispatchEvent(new PopStateEvent("popstate"));
    await waitFor(() =>
      expect(sessionButtons()[0]).toHaveClass("active"),
    );
    expect(window.location.search).toBe("?session=hs_a");
    expect(streams.filter((p) => p === "/api/sessions/hs_a/stream")).toHaveLength(2);
  });
});
