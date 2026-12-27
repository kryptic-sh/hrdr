import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import App from "../src/App.svelte";
import {
  COMMAND_NOTE_TEXT,
  clearCommandNoteForTurn,
  clearCommandNotes,
  commandNoteFor,
} from "../src/lib/command-note.js";
import {
  authResponse,
  capturePollTimer,
  controllableSse,
  installFetch,
  jsonResponse,
  makeSession,
  sseFrame,
} from "./helpers.js";

describe("command note classification", () => {
  it("marks a command word and leaves a path as text", () => {
    expect(commandNoteFor("/new")).toBe(COMMAND_NOTE_TEXT);
    expect(commandNoteFor("/compact now")).toBe(COMMAND_NOTE_TEXT);
    expect(commandNoteFor("!git status")).toBe(COMMAND_NOTE_TEXT);
    expect(commandNoteFor("! ls -la")).toBe(COMMAND_NOTE_TEXT);
    // `:!cmd` is the same shell escape under the TUI's ex-style prefix.
    expect(commandNoteFor(":!git status")).toBe(COMMAND_NOTE_TEXT);
    expect(commandNoteFor(":! ls -la")).toBe(COMMAND_NOTE_TEXT);
    // `:!` with no command is the same usage error as a bare `!`, and a
    // space after the colon is not the escape at all.
    expect(commandNoteFor(":!")).toBe("");
    expect(commandNoteFor(":!   ")).toBe("");
    expect(commandNoteFor(": !ls")).toBe("");
    // The TUI's shape rule: another `/` or a `.` in the first token is a
    // path, not a command.
    expect(commandNoteFor("/usr/bin is a directory")).toBe("");
    expect(commandNoteFor("/etc/hosts looks wrong")).toBe("");
    expect(commandNoteFor("/a.b")).toBe("");
    expect(commandNoteFor("/")).toBe("");
    // `!` with no command is a usage error, not a command that ran.
    expect(commandNoteFor("!")).toBe("");
    expect(commandNoteFor("!   ")).toBe("");
    expect(commandNoteFor("plain prompt")).toBe("");
    expect(commandNoteFor(":name arg")).toBe("");
    expect(commandNoteFor("")).toBe("");
    expect(commandNoteFor(null)).toBe("");
  });

  it("keeps a note on the newest prompt only", () => {
    const items = [
      { type: "user", text: "/clear", commandNote: COMMAND_NOTE_TEXT },
      { type: "turn-divider", text: "Turn started" },
    ];
    expect(clearCommandNotes(items)).toBe(true);
    expect(items[0].commandNote).toBe("");
    expect(clearCommandNotes(items)).toBe(false);
  });

  it("drops the note under the prompt a turn starts for", () => {
    const items = [{ type: "user", text: "/init", commandNote: COMMAND_NOTE_TEXT }];
    expect(clearCommandNoteForTurn(items)).toBe(true);
    expect(items[0].commandNote).toBe("");
    expect(clearCommandNoteForTurn(items)).toBe(false);
    // A note under an older prompt survives a turn that belongs to a newer
    // one; clearCommandNotes has already dropped it when one was sent.
    const older = [
      { type: "user", text: "/clear", commandNote: COMMAND_NOTE_TEXT },
      { type: "user", text: "hello" },
    ];
    expect(clearCommandNoteForTurn(older)).toBe(false);
    expect(older[0].commandNote).toBe(COMMAND_NOTE_TEXT);
    expect(clearCommandNoteForTurn([{ type: "notice", text: "x" }])).toBe(false);
    expect(clearCommandNoteForTurn([])).toBe(false);
  });
});

function installPage(stream) {
  capturePollTimer();
  const promptRequests = [];
  let streamCalls = 0;
  installFetch((path, init) => {
    if (path === "/api/auth") return authResponse("bearer");
    if (path === "/api/sessions") return jsonResponse([makeSession()]);
    if (path === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      if (streamCalls === 1) return stream.response;
      return { ...stream.response, body: null };
    }
    if (path === "/api/sessions/hs_a/prompt") {
      promptRequests.push(JSON.parse(init.body));
      return jsonResponse({ ok: true });
    }
    throw new Error("unexpected fetch " + path);
  });
  return { promptRequests };
}

async function sendPrompt(text) {
  const input = document.querySelector("#prompt-input");
  await waitFor(() => expect(input).not.toBeDisabled());
  await fireEvent.input(input, { target: { value: text } });
  await fireEvent.click(screen.getByRole("button", { name: "Send" }));
}

describe("command note on the page", () => {
  it("notes an accepted command prompt and clears it when a turn starts", async () => {
    const stream = controllableSse();
    installPage(stream);

    render(App);
    await sendPrompt("/new");
    await waitFor(() =>
      expect(document.querySelector(".command-note")).toHaveTextContent(
        COMMAND_NOTE_TEXT,
      ),
    );
    expect(screen.getByText("/new")).toBeInTheDocument();

    // The turn's output streams here, so the note would now be false.
    stream.push(sseFrame(1, "turn_start"));
    await waitFor(() =>
      expect(document.querySelector(".command-note")).toBeNull(),
    );
    expect(screen.getByText("/new")).toBeInTheDocument();
  });

  it("shows no note for a plain prompt or a path", async () => {
    const stream = controllableSse();
    installPage(stream);

    render(App);
    await sendPrompt("/usr/bin is a directory");
    await waitFor(() =>
      expect(screen.getByText("/usr/bin is a directory")).toBeInTheDocument(),
    );
    expect(document.querySelector(".command-note")).toBeNull();

    await sendPrompt("plain words");
    await waitFor(() => expect(screen.getByText("plain words")).toBeInTheDocument());
    expect(document.querySelector(".command-note")).toBeNull();
  });

  it("adds no note when the turn began before the send was answered", async () => {
    const stream = controllableSse();
    capturePollTimer();
    let answer;
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") return stream.response;
      if (path === "/api/sessions/hs_a/prompt") {
        return new Promise((resolve) => {
          answer = () => resolve(jsonResponse({ ok: true }));
        });
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await sendPrompt("/init");
    stream.push(sseFrame(1, "turn_start"));
    await waitFor(() =>
      expect(screen.getByText("Turn started")).toBeInTheDocument(),
    );
    answer();

    await waitFor(() => expect(screen.getByText("/init")).toBeInTheDocument());
    expect(document.querySelector(".command-note")).toBeNull();
  });

  it("drops the note under a command once a newer prompt is sent", async () => {
    installPage(controllableSse());

    render(App);
    await sendPrompt("/new");
    await waitFor(() =>
      expect(document.querySelector(".command-note")).not.toBeNull(),
    );
    await sendPrompt("plain words");
    await waitFor(() => expect(screen.getByText("plain words")).toBeInTheDocument());
    expect(document.querySelector(".command-note")).toBeNull();
  });

  it("adds no prompt at all when the session refuses the command", async () => {
    const stream = controllableSse();
    capturePollTimer();
    installFetch((path) => {
      if (path === "/api/auth") return authResponse("bearer");
      if (path === "/api/sessions") return jsonResponse([makeSession()]);
      if (path === "/api/sessions/hs_a/stream") return stream.response;
      if (path === "/api/sessions/hs_a/prompt") {
        return jsonResponse({ ok: false, error: "unknown command: /exprot" });
      }
      throw new Error("unexpected fetch " + path);
    });

    render(App);
    await sendPrompt("/exprot");
    await waitFor(() =>
      expect(screen.getByText(/Send failed/)).toBeInTheDocument(),
    );
    expect(document.querySelector(".msg-user")).toBeNull();
    expect(document.querySelector(".command-note")).toBeNull();
  });
});
