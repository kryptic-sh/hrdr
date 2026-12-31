import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import App from "../src/App.svelte";
import {
  authResponse,
  capturePollTimer,
  errorResponse,
  hangingStreamResponse,
  installFetch,
  jsonResponse,
  makeSession,
  sseFrame,
  sseResponse,
  storeAuthToken,
  storedAuthToken,
} from "./helpers.js";

function installSessions(sessions) {
  capturePollTimer();
  installFetch((path) => {
    if (path === "/api/auth") return authResponse("bearer");
    if (path === "/api/sessions") return jsonResponse(sessions);
    if (path.startsWith("/api/sessions/") && path.endsWith("/stream")) {
      return hangingStreamResponse();
    }
    throw new Error("unexpected fetch " + path);
  });
}

describe("sessions waiting for an answer", () => {
  it("stands their count on the Sessions button and the tab title", async () => {
    // The waiting session is last in the server's list; the page must still
    // show it first and open it.
    installSessions([
      makeSession({
        hub_session_id: "hs_c",
        session_name: "session c",
        run_state: "idle",
      }),
      makeSession({
        hub_session_id: "hs_b",
        session_name: "session b",
        run_state: "running",
      }),
      makeSession({
        hub_session_id: "hs_a",
        session_name: "session a",
        run_state: "waiting_ask",
      }),
    ]);

    render(App);
    await waitFor(() => expect(document.querySelector(".wait-badge")).not.toBeNull());
    // planSelection opens the first of the waiting block — the session that
    // stands last in the server's list.
    expect(document.querySelector("#active-title").textContent).toContain(
      "session a",
    );
    expect(document.querySelector(".wait-badge").textContent).toBe("1");
    expect(
      screen.getByLabelText("Toggle sessions, 1 session waits for an answer"),
    ).toBeInTheDocument();
    await waitFor(() => expect(document.title).toBe("(1) hrdr hub"));

    // The rendered order: the waiting block first, the machine block below
    // holding the rest in the order the server sent them.
    await waitFor(() =>
      expect(document.querySelectorAll(".session-item").length).toBe(3),
    );
    const rows = [...document.querySelectorAll(".session-item")].map(
      (row) => row.querySelector(".session-name").textContent,
    );
    expect(rows).toEqual(["session a", "session c", "session b"]);
    const firstHeader = document.querySelector(".machine-header span");
    expect(firstHeader.textContent).toBe("Waiting for you");
  });

  it("keeps keyboard focus on a row when a state change moves it", async () => {
    const other = {
      hub_session_id: "hs_b",
      session_name: "session b",
      machine: "machine-b",
      node_fingerprint: "sha256:" + "b".repeat(64),
    };
    let sessions = [makeSession(), makeSession(other)];
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse(sessions);
      if (path.endsWith("/stream")) return hangingStreamResponse();
      throw new Error("unexpected fetch " + path);
    });
    const row = (name) =>
      [...document.querySelectorAll(".session-item")].find(
        (el) => el.querySelector(".session-name").textContent === name,
      );

    render(App);
    await waitFor(() => expect(row("session b")).toBeDefined());
    row("session b").focus();

    // Coming back online refreshes the list. Session b starts to wait: its row
    // moves up into the waiting block, where it names its machine.
    sessions = [makeSession(), makeSession({ ...other, run_state: "waiting_ask" })];
    window.dispatchEvent(new Event("online"));
    await waitFor(() =>
      expect(row("session b").querySelector(".session-meta").textContent).toContain(
        "machine-b",
      ),
    );
    await waitFor(() => expect(document.activeElement).toBe(row("session b")));

    // And back under its machine.
    sessions = [makeSession(), makeSession(other)];
    window.dispatchEvent(new Event("online"));
    await waitFor(() =>
      expect(document.querySelector(".wait-badge")).toBeNull(),
    );
    await waitFor(() => expect(document.activeElement).toBe(row("session b")));
  });

  it("drops the badge and the title when a question is answered here", async () => {
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        return jsonResponse([makeSession({ run_state: "waiting_ask" })]);
      }
      if (path === "/api/sessions/hs_a/stream") {
        return sseResponse([
          sseFrame(1, "ask_prompt", {
            request_id: "req1",
            question: "Pick",
            options: ["A"],
          }),
        ]);
      }
      if (path === "/api/sessions/hs_a/ask/req1") return jsonResponse({ ok: true });
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(screen.getByText("Pick")).toBeInTheDocument());
    await waitFor(() => expect(document.title).toBe("(1) hrdr hub"));
    expect(document.querySelector(".wait-badge")).not.toBeNull();

    await fireEvent.click(screen.getByRole("button", { name: "1. A" }));
    await waitFor(() => expect(document.querySelector(".wait-badge")).toBeNull());
    expect(document.title).toBe("hrdr hub");
  });

  it("counts nothing while the sign-in is shown", async () => {
    let signedIn = true;
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        if (!signedIn) return errorResponse(401);
        return jsonResponse([makeSession({ run_state: "waiting_ask" })]);
      }
      if (path.endsWith("/stream")) return hangingStreamResponse();
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(document.title).toBe("(1) hrdr hub"));

    // The hub came back with a new token.
    signedIn = false;
    window.dispatchEvent(new Event("online"));
    await waitFor(() =>
      expect(document.querySelector("#auth-overlay")).toHaveClass("visible"),
    );
    await waitFor(() => expect(document.title).toBe("hrdr hub"));
    expect(document.querySelector(".wait-badge")).toBeNull();
  });

  it("drops a list that was on its way when the reader signed out", async () => {
    storeAuthToken("token");
    const list = () => jsonResponse([makeSession({ run_state: "waiting_ask" })]);
    let fetches = 0;
    let answerHeld;
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        fetches += 1;
        if (fetches === 1) return list();
        // The second is answered by hand, the one after it never.
        return new Promise((resolve) => {
          if (fetches === 2) answerHeld = () => resolve(list());
        });
      }
      if (path.endsWith("/stream")) return hangingStreamResponse();
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await waitFor(() => expect(document.title).toBe("(1) hrdr hub"));
    window.dispatchEvent(new Event("online"));
    await waitFor(() => expect(fetches).toBe(2));
    await fireEvent.click(document.querySelector("#signout-btn"));
    answerHeld();
    await waitFor(() => expect(fetches).toBe(3));

    expect(storedAuthToken()).toBe("");
    expect(document.querySelector(".session-item")).toBeNull();
    expect(document.title).toBe("hrdr hub");
  });

  it("keeps the rows in place when a refresh reshuffles the list", async () => {
    const a = makeSession();
    const b = { hub_session_id: "hs_b", session_name: "session b" };
    let sessions = [a, makeSession(b)];
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse(sessions);
      if (path.endsWith("/stream")) return hangingStreamResponse();
      throw new Error("unexpected fetch " + path);
    });
    const rows = () =>
      [...document.querySelectorAll(".session-name")].map((el) => el.textContent);

    render(App);
    await waitFor(() => expect(rows()).toEqual(["session a", "session b"]));

    // Session b was seen last, so the server now sends it first.
    sessions = [makeSession({ ...b, run_state: "running" }), a];
    window.dispatchEvent(new Event("online"));
    await waitFor(() =>
      expect(document.querySelector("#session-list").textContent).toContain(
        "running",
      ),
    );
    expect(rows()).toEqual(["session a", "session b"]);
  });

  it("shows neither the badge nor a prefix when nothing waits", async () => {
    installSessions([
      makeSession({ hub_session_id: "hs_a", run_state: "idle" }),
      makeSession({ hub_session_id: "hs_b", run_state: "running" }),
    ]);

    render(App);
    await waitFor(() =>
      expect(document.querySelector(".session-item")).not.toBeNull(),
    );
    expect(document.querySelector(".wait-badge")).toBeNull();
    expect(document.querySelector("#menu-btn").getAttribute("aria-label")).toBe(
      "Toggle sessions",
    );
    await waitFor(() => expect(document.title).toBe("hrdr hub"));
  });
});
