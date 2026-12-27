// The quiet note under a prompt the session runs as a command rather than
// sending to the model.

// What the note says. It is only ever shown where it is true: see
// `commandNoteFor` for the shape rule and `clearCommandNoteForTurn` for the
// moment output starts showing here instead.
export const COMMAND_NOTE_TEXT =
  "Ran in the terminal; its output is not shown here yet.";

// The TUI's simple command shape (`route_submitted_input` in
// `crates/hrdr-tui/src/app/input.rs`): a `!` escape — or the same escape
// under the ex-style `:!` prefix, which is the same shell command there —
// with a non-empty command, or a first token of `/` plus a command-name
// word — letters, digits and hyphens only, no second `/` and no `.`.
// `/usr/bin is …` has another `/` in its first token and is a message, so it
// gets no note. Only the shape is taken from that rule: whether the name is
// a registered command the page cannot know, and a name the session rejects
// arrives as a failed send, which never adds the prompt at all.
export function commandNoteFor(text) {
  const trimmed = String(text || "").trim();
  const shellEscape = trimmed.startsWith(":!")
    ? trimmed.slice(2)
    : trimmed.startsWith("!")
      ? trimmed.slice(1)
      : null;
  if (shellEscape !== null) {
    return shellEscape.trim() ? COMMAND_NOTE_TEXT : "";
  }
  const first = trimmed.split(/\s+/)[0] || "";
  if (
    first.length > 1 &&
    first.startsWith("/") &&
    /^[A-Za-z0-9-]+$/.test(first.slice(1))
  ) {
    return COMMAND_NOTE_TEXT;
  }
  return "";
}

// A note is only ever true under the newest prompt: sending another prompt
// means the older command's output question is past, whatever turn follows.
export function clearCommandNotes(items) {
  if (!Array.isArray(items)) {
    return false;
  }
  let changed = false;
  for (const item of items) {
    if (item && item.type === "user" && item.commandNote) {
      item.commandNote = "";
      changed = true;
    }
  }
  return changed;
}

// A turn's output streams here, so a note under the prompt it belongs to would
// now be false: clear the note under the newest prompt. A note under an older
// prompt stays — that command produced no turn (`clearCommandNotes` already
// dropped it had a newer prompt arrived).
export function clearCommandNoteForTurn(items) {
  if (!Array.isArray(items)) {
    return false;
  }
  for (let index = items.length - 1; index >= 0; index -= 1) {
    const item = items[index];
    if (item && item.type === "user") {
      if (item.commandNote) {
        item.commandNote = "";
        return true;
      }
      return false;
    }
  }
  return false;
}
