// The hub composer's desktop keydown semantics, mirroring the TUI's plain
// editor (`crates/hrdr-editor/src/plain.rs`: `wants_submit` and the trailing
// `\` + Enter escape). A touch keyboard's Enter keeps inserting a newline, so
// the TUI bindings are gated on a fine pointer with hover.

export const DESKTOP_KEYBOARD_QUERY = "(hover: hover) and (pointer: fine)";

// True when the device reports the physical desktop keyboard the TUI bindings
// are written for. A host without `matchMedia` (jsdom) is not a desktop
// keyboard, so Enter stays a newline there and Ctrl/Cmd+Enter still sends.
export function hasDesktopKeyboard(win = window) {
  return Boolean(
    win &&
      typeof win.matchMedia === "function" &&
      win.matchMedia(DESKTOP_KEYBOARD_QUERY).matches,
  );
}

// True while an IME is composing: the Enter that confirms a composition must
// reach the IME, never send or become a newline.
export function isImeComposing(event) {
  return event.isComposing === true || event.keyCode === 229;
}

// What one composer keydown does:
// - `{ action: "submit" }` — send the draft (the caller prevents the default).
// - `{ action: "newline", value, caret }` — replace the draft with `value` and
//   put the caret at `caret` (the caller prevents the default), for the
//   newline gestures the browser does not perform or whose `\` escape must be
//   stripped.
// - `{ action: "none" }` — leave the key to the browser (typing, every other
//   chord, Shift+Enter without a pending backslash, the touch keyboard's
//   newline and IME composition).
//
// `selectionStart`/`selectionEnd` are the textarea's selection. A pending
// backslash is the character immediately before a collapsed caret, as in the
// TUI's `pending_backslash`.
export function promptKeydownAction(
  event,
  {
    desktop = false,
    value = "",
    selectionStart = value.length,
    selectionEnd = selectionStart,
  } = {},
) {
  if (event.key !== "Enter" || isImeComposing(event)) return { action: "none" };
  if (event.ctrlKey || event.metaKey) return { action: "submit" };
  if (!desktop) return { action: "none" };
  const start = Math.min(selectionStart, selectionEnd);
  const end = Math.max(selectionStart, selectionEnd);
  const pendingBackslash =
    start === end && start > 0 && value[start - 1] === "\\";
  if (pendingBackslash) {
    return {
      action: "newline",
      value: value.slice(0, start - 1) + "\n" + value.slice(start),
      caret: start,
    };
  }
  // Alt+Enter inserts no newline in a browser textarea, so the page writes it.
  // Shift+Enter inserts the same newline itself and keeps the native undo
  // stack, so it is left to the browser.
  if (event.altKey) {
    return {
      action: "newline",
      value: value.slice(0, start) + "\n" + value.slice(end),
      caret: start + 1,
    };
  }
  if (event.shiftKey) return { action: "none" };
  return { action: "submit" };
}
