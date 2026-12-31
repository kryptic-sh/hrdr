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

describe("Svelte hub PWA auth and selection", () => {
  it("loads grouped sessions, streams with bearer auth, and preserves offline selection", async () => {
    storeAuthToken("stored-token");
    const requests = [];
    const sessions = [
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
      makeSession({
        hub_session_id: "hs_off",
        session_id: "sess-off",
        session_name: "offline one",
        machine: "solo",
        node_fingerprint: "sha256:" + "c".repeat(64),
        connected: false,
        run_state: "running",
      }),
    ];
    installFetch((path, init) => {
      requests.push({ path, init });
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse(sessions);
      if (path.endsWith("/stream")) return hangingStreamResponse();
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("alpha")).toBeInTheDocument());
    expect(screen.getByText("box (aaaaaaaaaaaaaaaa)")).toBeInTheDocument();
    expect(screen.getByText("box (bbbbbbbbbbbbbbbb)")).toBeInTheDocument();
    expect(screen.getByText("solo")).toBeInTheDocument();

    const authRequest = requests.find((r) => r.path === "/api/auth");
    expect(authRequest.init).toEqual({ cache: "no-store" });
    const sessionsRequest = requests.find((r) => r.path === "/api/sessions");
    expect(sessionsRequest.init.headers.Authorization).toBe("Bearer stored-token");

    await waitFor(() =>
      expect(requests.some((r) => r.path === "/api/sessions/hs_a/stream")).toBe(true),
    );
    const streamRequest = requests.find((r) => r.path === "/api/sessions/hs_a/stream");
    expect(streamRequest.init.headers).toEqual({
      Accept: "text/event-stream",
      Authorization: "Bearer stored-token",
    });
    expect(streamRequest.init.cache).toBe("no-store");
    expect(storedAuthToken()).toBe("stored-token");
    await waitFor(() => expect(screen.getByText("Live")).toBeInTheDocument());

    expect(screen.getByText("alpha · box (aaaaaaaaaaaaaaaa)")).toBeInTheDocument();
    expect(screen.getByText("provider://model · /tmp · idle")).toBeInTheDocument();
    expect(document.querySelector("#signout-btn")).not.toHaveAttribute("hidden");
    expect(document.querySelector("#cancel-btn")).toHaveAttribute("hidden");
    expect(screen.getByRole("button", { name: "Send" })).toBeInTheDocument();

    const buttons = sessionButtons();
    expect(buttons).toHaveLength(3);
    await fireEvent.click(buttons[1]);
    await waitFor(() => expect(buttons[1]).toHaveClass("active"));
    expect(document.querySelector("#cancel-btn")).not.toHaveAttribute("hidden");
    expect(document.querySelector("#steer-toggle")).toBeNull();
    expect(screen.getByRole("button", { name: "Send" })).toBeInTheDocument();
    expect(document.querySelector("#prompt-input")).not.toBeDisabled();

    await fireEvent.click(buttons[2]);
    await waitFor(() => expect(document.querySelector("#stream-badge")).toHaveTextContent("Offline"));
    const notice = document.querySelector('[data-kind="offline"]');
    expect(notice).toHaveTextContent(
      "Session is offline. The transcript is preserved and the stream will resume when the session reconnects.",
    );
    expect(document.querySelector("#prompt-input")).toBeDisabled();
    expect(document.querySelector("#send-btn")).toBeDisabled();
    expect(document.querySelector("#cancel-btn")).toHaveAttribute("hidden");
  });

  it("recovers auth metadata before loading sessions with a stored bearer token", async () => {
    storeAuthToken("valid-stored-token");
    let authFetches = 0;
    const sessionHeaders = [];
    let streamFetches = 0;
    installFetch((path, init) => {
      if (path === "/api/auth") {
        authFetches += 1;
        if (authFetches === 1) throw new Error("auth metadata unavailable");
        return authResponse("bearer");
      }
      if (path === "/api/sessions") {
        sessionHeaders.push(Object.assign({}, init.headers || {}));
        return jsonResponse([makeSession()]);
      }
      if (path.endsWith("/stream")) {
        streamFetches += 1;
        return errorResponse(404);
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(streamFetches).toBeGreaterThanOrEqual(1));
    expect(authFetches).toBe(2);
    expect(sessionHeaders.length).toBeGreaterThanOrEqual(1);
    expect(sessionHeaders[0].Authorization).toBe("Bearer valid-stored-token");
    expect(document.querySelector("#auth-overlay")).not.toHaveClass("visible");
    expect(document.querySelector("#auth-error").textContent).toBe("");
  });

  it("shows the bearer form without a false invalid-token error when the 401 sent no bearer", async () => {
    storeAuthToken("valid-stored-token");
    let authFetches = 0;
    const sessionHeaders = [];
    installFetch((path, init) => {
      if (path === "/api/auth") {
        authFetches += 1;
        if (authFetches <= 2) throw new Error("auth metadata unavailable");
        return authResponse("bearer");
      }
      if (path === "/api/sessions") {
        sessionHeaders.push(Object.assign({}, init.headers || {}));
        return errorResponse(401);
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(document.querySelector("#auth-overlay")).toHaveClass("visible"),
    );
    expect(authFetches).toBe(3);
    expect(sessionHeaders.length).toBeGreaterThanOrEqual(1);
    expect(sessionHeaders[0].Authorization).toBeUndefined();
    expect(document.querySelector("#auth-error").textContent).toBe("");
    expect(document.querySelector("#auth-title")).toHaveTextContent("Sign in to hrdr hub");
    expect(document.querySelector("#auth-token-fields")).not.toHaveAttribute("hidden");
  });

  it("shows only Tailscale retry UX and clears a stored bearer token", async () => {
    storeAuthToken("old-token");
    window.sessionStorage.setItem("hrdr_hub_token", "old-token");
    let authFetches = 0;
    installFetch((path) => {
      if (path === "/api/auth") {
        authFetches += 1;
        return authResponse("tailscale");
      }
      if (path === "/api/sessions") return errorResponse(401);
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(document.querySelector("#auth-overlay")).toHaveClass("visible"),
    );
    expect(window.sessionStorage.getItem("hrdr_hub_token")).toBeNull();
    expect(storedAuthToken()).toBe("");
    expect(document.cookie).not.toContain("hrdr_hub_token");
    expect(document.querySelector("#auth-title")).toHaveTextContent(
      "Tailscale authentication required",
    );
    const description = document.querySelector("#auth-description").textContent;
    for (const copy of [
      "tailscale serve or a trusted local proxy",
      "allowed Tailscale account",
      "bearer tokens are not used",
      "sign out through Tailscale",
    ]) {
      expect(description).toContain(copy);
    }
    expect(document.querySelector("#auth-token-fields")).toHaveAttribute("hidden");
    expect(document.querySelector("#auth-connect-btn")).toHaveAttribute("hidden");
    expect(document.querySelector("#auth-retry-btn")).not.toHaveAttribute("hidden");
    expect(document.querySelector("#signout-btn")).toHaveAttribute("hidden");
    expect(document.querySelector("#auth-error")).toHaveTextContent(
      "Tailscale authentication failed. Sign in with the allowed account and retry.",
    );

    const beforeRetry = authFetches;
    await fireEvent.click(document.querySelector("#auth-retry-btn"));
    await waitFor(() => expect(authFetches).toBeGreaterThan(beforeRetry));
    expect(document.querySelector("#auth-overlay")).toHaveClass("visible");
  });

  it("shows an expired-token error when a bearer request got 401 with auth attached", async () => {
    storeAuthToken("expired-token");
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return errorResponse(401);
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(document.querySelector("#auth-overlay")).toHaveClass("visible"),
    );
    expect(document.querySelector("#auth-error")).toHaveTextContent(
      "Invalid or expired bearer token.",
    );
    expect(document.querySelector("#auth-title")).toHaveTextContent("Sign in to hrdr hub");
    expect(document.querySelector("#auth-token-fields")).not.toHaveAttribute("hidden");
    expect(document.querySelector("#auth-connect-btn")).not.toHaveAttribute("hidden");
    expect(document.querySelector("#auth-retry-btn")).toHaveAttribute("hidden");
    expect(document.querySelector("#signout-btn")).toHaveAttribute("hidden");
    // The rejected token is dropped so the next tab asks for a new one.
    expect(storedAuthToken()).toBe("");
    expect(document.cookie).not.toContain("expired-token");
  });

  it("migrates a legacy sessionStorage token into the cookie", async () => {
    window.sessionStorage.setItem("hrdr_hub_token", "legacy-token");
    const sessionHeaders = [];
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        sessionHeaders.push(Object.assign({}, init.headers || {}));
        return jsonResponse([]);
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(storedAuthToken()).toBe("legacy-token"));
    expect(window.sessionStorage.getItem("hrdr_hub_token")).toBeNull();
    await waitFor(() => expect(sessionHeaders.length).toBeGreaterThan(0));
    expect(sessionHeaders[0].Authorization).toBe("Bearer legacy-token");
  });

  it("stores a bearer login in the cookie and clears it on sign-out", async () => {
    const sessionHeaders = [];
    installFetch((path, init) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        sessionHeaders.push(Object.assign({}, init.headers || {}));
        if ((init.headers || {}).Authorization !== "Bearer good-token") {
          return errorResponse(401);
        }
        return jsonResponse([makeSession()]);
      }
      if (path.endsWith("/stream")) return hangingStreamResponse();
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(document.querySelector("#auth-overlay")).toHaveClass("visible"),
    );
    expect(document.querySelector("#auth-error").textContent).toBe("");
    expect(storedAuthToken()).toBe("");

    await fireEvent.input(document.querySelector("#auth-token-input"), {
      target: { value: "good-token" },
    });
    await fireEvent.click(document.querySelector("#auth-connect-btn"));
    await waitFor(() =>
      expect(screen.getByText("session a")).toBeInTheDocument(),
    );
    expect(storedAuthToken()).toBe("good-token");
    expect(sessionHeaders.some((headers) => headers.Authorization === "Bearer good-token")).toBe(
      true,
    );
    expect(window.sessionStorage.getItem("hrdr_hub_token")).toBeNull();

    await fireEvent.click(document.querySelector("#signout-btn"));
    await waitFor(() =>
      expect(document.querySelector("#auth-overlay")).toHaveClass("visible"),
    );
    expect(storedAuthToken()).toBe("");
    expect(window.sessionStorage.getItem("hrdr_hub_token")).toBeNull();
  });

  it.each([404, 400, 403])(
    "halts the stream after HTTP %i and does not restart it on session polling",
    async (status) => {
      const pollTimer = capturePollTimer();
      let streamFetches = 0;
      installFetch((path) => {
        if (path === "/api/auth") return authResponse("bearer");
        if (path === "/api/sessions") return jsonResponse([makeSession()]);
        if (path.endsWith("/stream")) {
          streamFetches += 1;
          return errorResponse(status);
        }
        throw new Error("unexpected fetch " + path);
      });

      render(App);
      await waitFor(() => expect(pollTimer.pollFn).not.toBeNull());
      await waitFor(() => expect(streamFetches).toBeGreaterThanOrEqual(1));
      expect(streamFetches).toBe(1);
      await waitFor(() =>
        expect(screen.getByRole("alert")).toHaveTextContent(
          status === 404
            ? "Session no longer exists on the hub."
            : "Stream failed: HTTP " + status,
        ),
      );

      await pollTimer.pollFn();
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(streamFetches).toBe(1);

      await fireEvent.click(document.querySelector("#refresh-btn"));
      await waitFor(() => expect(streamFetches).toBeGreaterThanOrEqual(2));
      expect(streamFetches).toBe(2);
    },
  );

  it("skips session polling while the auth modal is visible", async () => {
    const pollTimer = capturePollTimer();
    let sessionFetches = 0;
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        sessionFetches += 1;
        return errorResponse(401);
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() =>
      expect(document.querySelector("#auth-overlay")).toHaveClass("visible"),
    );
    await waitFor(() => expect(pollTimer.pollFn).not.toBeNull());
    const before = sessionFetches;
    await pollTimer.pollFn();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(sessionFetches).toBe(before);
  });

  it("registers the static-shell service worker with scope / and no update cache", async () => {
    const register = vi.fn(() => Promise.resolve({ scope: "/" }));
    Object.defineProperty(window.navigator, "serviceWorker", {
      value: { register },
      configurable: true,
    });
    try {
      installFetch((path) => {
        if (path === "/api/auth") return authResponse("bearer");
        if (path === "/api/sessions") return jsonResponse([]);
        throw new Error("unexpected fetch " + path);
      });
      render(App);
      await waitFor(() =>
        expect(register).toHaveBeenCalledWith("/sw.js", {
          scope: "/",
          updateViaCache: "none",
        }),
      );
    } finally {
      delete window.navigator.serviceWorker;
    }
  });
});
