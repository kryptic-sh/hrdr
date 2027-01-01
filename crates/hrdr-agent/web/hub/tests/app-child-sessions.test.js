import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import App from "../src/App.svelte";
import {
  authResponse,
  capturePollTimer,
  controllableSse,
  hangingStreamResponse,
  installFetch,
  jsonResponse,
  makeSession,
  sseFrame,
  sseResponse,
} from "./helpers.js";

// A child (sub-agent) session as the hub summarises one: the parent's
// `session_name` inherited, its own `child_label` beside it.
function childSession(id, label, runState) {
  return makeSession({
    hub_session_id: id,
    session_id: id,
    session_name: "session a",
    child_label: label,
    parent_hub_session_id: "hs_a",
    run_state: runState,
  });
}

function sessionRows() {
  return [...document.querySelectorAll("#session-list .session-item")];
}

function subagentTabs() {
  return [...document.querySelectorAll("#subagent-bar .subagent-tab")];
}

function installPage(sessions) {
  capturePollTimer();
  installFetch((path) => {
    if (path === "/api/auth") return authResponse("bearer");
    if (path === "/api/sessions") return jsonResponse(sessions);
    if (path === "/api/sessions/hs_a/stream") {
      return sseResponse([sseFrame(1, "text_delta", { text: "parent reply" })]);
    }
    if (path === "/api/sessions/hc_one/stream") {
      return sseResponse([sseFrame(1, "text_delta", { text: "one reply" })]);
    }
    if (path === "/api/sessions/hc_two/stream") {
      return sseResponse([sseFrame(1, "text_delta", { text: "two reply" })]);
    }
    throw new Error("unexpected fetch " + path);
  });
}

function installChildren() {
  installPage([
    makeSession(),
    childSession("hc_one", "sub-agent: one", "running"),
    childSession("hc_two", "sub-agent: two", "finished"),
  ]);
}

describe("sub-agent sessions in the hub page", () => {
  it("nests a child session under its parent, labelled and with its own status", async () => {
    installChildren();
    render(App);

    await waitFor(() => expect(sessionRows().length).toBe(3));
    const rows = sessionRows();
    // The parent first, its children straight under it.
    expect(rows.map((row) => row.dataset.sessionId)).toEqual([
      "hs_a",
      "hc_one",
      "hc_two",
    ]);
    expect(rows[1].classList.contains("session-child")).toBe(true);
    expect(rows[2].classList.contains("session-child")).toBe(true);
    expect(rows[0].classList.contains("session-child")).toBe(false);
    // A child is named by its own label, never the name it inherited.
    expect(rows.map((row) => row.querySelector(".session-name").textContent)).toEqual([
      "session a",
      "sub-agent: one",
      "sub-agent: two",
    ]);
    expect(rows[2].querySelector(".session-state-pill").textContent).toBe(
      "finished",
    );
    expect(
      rows[2].querySelector(".status-dot").classList.contains("status-finished"),
    ).toBe(true);
    expect(
      rows[1].querySelector(".status-dot").classList.contains("status-running"),
    ).toBe(true);
  });

  it("shows a child's transcript on its own, reachable from the sidebar", async () => {
    installChildren();
    render(App);
    await waitFor(() =>
      expect(document.querySelector(".msg-assistant")).toHaveTextContent(
        "parent reply",
      ),
    );

    await fireEvent.click(
      document.querySelector('.session-item[data-session-id="hc_one"]'),
    );
    await waitFor(() =>
      expect(document.querySelector(".msg-assistant")).toHaveTextContent(
        "one reply",
      ),
    );
    // The parent's transcript is not mixed into the child's view.
    expect(document.querySelectorAll(".msg-assistant").length).toBe(1);
    expect(document.querySelector(".msg-assistant")).not.toHaveTextContent(
      "parent reply",
    );
    expect(document.querySelector("#active-title").textContent).toContain(
      "sub-agent: one · sub-agent",
    );
    expect(document.querySelector("#active-sub").textContent).toContain("running");
  });

  it("selects the parent's and its children's transcripts from one tab bar", async () => {
    installChildren();
    render(App);
    await waitFor(() =>
      expect(document.querySelector("#subagent-bar")).not.toBeNull(),
    );

    expect(subagentTabs().map((tab) => tab.textContent.trim())).toEqual([
      "Main",
      "sub-agent: one",
      "sub-agent: two",
    ]);
    expect(subagentTabs()[0].getAttribute("aria-selected")).toBe("true");
    expect(subagentTabs()[2].getAttribute("aria-selected")).toBe("false");
    // Each child tab carries the child's own status.
    expect(
      subagentTabs()[2].querySelector(".status-dot").classList.contains(
        "status-finished",
      ),
    ).toBe(true);

    await fireEvent.click(subagentTabs()[2]);
    await waitFor(() =>
      expect(document.querySelector(".msg-assistant")).toHaveTextContent(
        "two reply",
      ),
    );
    expect(subagentTabs()[2].getAttribute("aria-selected")).toBe("true");
    expect(subagentTabs()[0].getAttribute("aria-selected")).toBe("false");
    // Switching back to Main returns to the session's own transcript.
    await fireEvent.click(subagentTabs()[0]);
    await waitFor(() =>
      expect(document.querySelector(".msg-assistant")).toHaveTextContent(
        "parent reply",
      ),
    );
    expect(subagentTabs()[0].getAttribute("aria-selected")).toBe("true");
  });

  it("treats a sub-agent's transcript as view only", async () => {
    installChildren();
    render(App);
    await waitFor(() =>
      expect(document.querySelector(".msg-assistant")).toHaveTextContent(
        "parent reply",
      ),
    );
    expect(document.querySelector("#prompt-input")).not.toBeDisabled();

    await fireEvent.click(subagentTabs()[1]);
    await waitFor(() =>
      expect(document.querySelector(".msg-assistant")).toHaveTextContent(
        "one reply",
      ),
    );
    // The hub refuses every command route for a child, so the page offers none.
    expect(document.querySelector("#prompt-input")).toBeDisabled();
    expect(screen.getByRole("button", { name: "Send" })).toBeDisabled();
    expect(document.querySelector("#prompt-input").placeholder).toBe(
      "Sub-agent transcripts are view only.",
    );
    expect(document.querySelector("#cancel-btn").hidden).toBe(true);

    await fireEvent.click(subagentTabs()[0]);
    await waitFor(() =>
      expect(document.querySelector("#prompt-input")).not.toBeDisabled(),
    );
    expect(document.querySelector("#prompt-input").placeholder).toBe(
      "Send a prompt to this session…",
    );
  });

  it("draws no sub-agent selector for a session without children", async () => {
    installPage([makeSession()]);
    render(App);
    await waitFor(() =>
      expect(document.querySelector(".msg-assistant")).toHaveTextContent(
        "parent reply",
      ),
    );
    expect(document.querySelector("#subagent-bar")).toBeNull();
  });

  it("shows no failed-turn note on a sub-agent", async () => {
    capturePollTimer();
    const parentStream = controllableSse();
    const childStream = controllableSse();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        return jsonResponse([
          makeSession(),
          childSession("hc_one", "sub-agent: one", "running"),
        ]);
      }
      if (path === "/api/sessions/hs_a/stream") return parentStream.response;
      if (path === "/api/sessions/hc_one/stream") return childStream.response;
      throw new Error("unexpected fetch " + path);
    });
    render(App);
    await waitFor(() =>
      expect(
        document.querySelector('.session-item[data-session-id="hc_one"]'),
      ).not.toBeNull(),
    );
    await fireEvent.click(
      document.querySelector('.session-item[data-session-id="hc_one"]'),
    );
    await waitFor(() =>
      expect(document.querySelector("#prompt-input")).toBeDisabled(),
    );

    // The child's own status says its turn failed and waits for another try.
    // The note offers "Don't retry", a command the hub refuses for a child, so
    // the page shows neither the note nor the button.
    childStream.push(
      sseFrame(1, "status_update", {
        run_state: "idle",
        detail: "failed turn: next try 14:32 (UTC+08:00)",
      }),
    );
    await waitFor(() =>
      expect(document.querySelector("#active-sub").textContent).toContain(
        "idle",
      ),
    );
    expect(document.querySelector("#failed-turn").textContent).toBe("");
    expect(document.querySelector("#cancel-btn").hidden).toBe(true);
  });

  it("refuses an ask reply on a sub-agent without sending it", async () => {
    capturePollTimer();
    const childStream = controllableSse();
    const paths = [];
    installFetch((path) => {
      paths.push(path);
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") {
        return jsonResponse([
          makeSession(),
          childSession("hc_one", "sub-agent: one", "running"),
        ]);
      }
      if (path === "/api/sessions/hs_a/stream") return hangingStreamResponse();
      if (path === "/api/sessions/hc_one/stream") return childStream.response;
      throw new Error("unexpected fetch " + path);
    });
    render(App);
    await waitFor(() =>
      expect(
        document.querySelector('.session-item[data-session-id="hc_one"]'),
      ).not.toBeNull(),
    );
    await fireEvent.click(
      document.querySelector('.session-item[data-session-id="hc_one"]'),
    );
    await waitFor(() =>
      expect(document.querySelector("#prompt-input")).toBeDisabled(),
    );
    childStream.push(
      sseFrame(1, "ask_prompt", {
        request_id: "req1",
        question: "Pick",
        options: ["A"],
      }),
    );
    await waitFor(() => expect(screen.getByText("Pick")).toBeInTheDocument());

    await fireEvent.click(screen.getByRole("button", { name: "1. A" }));
    await waitFor(() =>
      expect(document.querySelector("#toast").textContent).toBe(
        "Sub-agent transcripts are view only; reply not sent.",
      ),
    );
    expect(paths.filter((path) => path.includes("/ask/"))).toEqual([]);
  });
});
