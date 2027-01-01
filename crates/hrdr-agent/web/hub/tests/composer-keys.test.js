import { describe, expect, it } from "vitest";
import {
  DESKTOP_KEYBOARD_QUERY,
  hasDesktopKeyboard,
  promptKeydownAction,
} from "../src/lib/composer-keys.js";

function key(overrides = {}) {
  return { key: "Enter", ...overrides };
}

describe("hasDesktopKeyboard", () => {
  it("reads the fine-pointer hover media query", () => {
    const queries = [];
    const win = {
      matchMedia(query) {
        queries.push(query);
        return { matches: true };
      },
    };
    expect(hasDesktopKeyboard(win)).toBe(true);
    expect(queries).toEqual([DESKTOP_KEYBOARD_QUERY]);
  });

  it("is false for a coarse pointer or a host without matchMedia", () => {
    expect(
      hasDesktopKeyboard({ matchMedia: () => ({ matches: false }) }),
    ).toBe(false);
    expect(hasDesktopKeyboard({})).toBe(false);
  });
});

describe("promptKeydownAction", () => {
  it("sends on plain Enter for a desktop keyboard", () => {
    expect(promptKeydownAction(key(), { desktop: true, value: "hi" })).toEqual(
      { action: "submit" },
    );
  });

  it("leaves plain Enter to the browser on a touch keyboard", () => {
    expect(promptKeydownAction(key(), { desktop: false, value: "hi" })).toEqual(
      { action: "none" },
    );
  });

  it("sends on Ctrl+Enter and Cmd+Enter on every keyboard", () => {
    for (const desktop of [true, false]) {
      expect(
        promptKeydownAction(key({ ctrlKey: true }), { desktop, value: "hi" }),
      ).toEqual({ action: "submit" });
      expect(
        promptKeydownAction(key({ metaKey: true }), { desktop, value: "hi" }),
      ).toEqual({ action: "submit" });
    }
  });

  it("leaves Shift+Enter without a pending backslash to the browser", () => {
    expect(
      promptKeydownAction(key({ shiftKey: true }), {
        desktop: true,
        value: "ab",
        selectionStart: 2,
        selectionEnd: 2,
      }),
    ).toEqual({ action: "none" });
  });

  it("inserts a newline on Alt+Enter", () => {
    expect(
      promptKeydownAction(key({ altKey: true }), {
        desktop: true,
        value: "ab",
        selectionStart: 2,
        selectionEnd: 2,
      }),
    ).toEqual({ action: "newline", value: "ab\n", caret: 3 });
  });

  it("replaces a selection with the Alt+Enter newline", () => {
    expect(
      promptKeydownAction(key({ altKey: true }), {
        desktop: true,
        value: "abcd",
        selectionStart: 1,
        selectionEnd: 3,
      }),
    ).toEqual({ action: "newline", value: "a\nd", caret: 2 });
  });

  it("leaves Shift+Enter and Alt+Enter to the browser on a touch keyboard", () => {
    for (const modifier of ["shiftKey", "altKey"]) {
      expect(
        promptKeydownAction(key({ [modifier]: true }), {
          desktop: false,
          value: "ab",
        }),
      ).toEqual({ action: "none" });
    }
  });

  it("turns a trailing backslash plus Enter into a newline and strips the backslash", () => {
    expect(
      promptKeydownAction(key(), {
        desktop: true,
        value: "a\\",
        selectionStart: 2,
        selectionEnd: 2,
      }),
    ).toEqual({ action: "newline", value: "a\n", caret: 2 });
  });

  it("strips the backslash at the caret, not only at the end", () => {
    expect(
      promptKeydownAction(key(), {
        desktop: true,
        value: "a\\bc",
        selectionStart: 2,
        selectionEnd: 2,
      }),
    ).toEqual({ action: "newline", value: "a\nbc", caret: 2 });
  });

  it("strips a pending backslash on Shift+Enter too", () => {
    expect(
      promptKeydownAction(key({ shiftKey: true }), {
        desktop: true,
        value: "a\\",
        selectionStart: 2,
        selectionEnd: 2,
      }),
    ).toEqual({ action: "newline", value: "a\n", caret: 2 });
  });

  it("sends when the backslash is not immediately before the caret", () => {
    expect(
      promptKeydownAction(key(), {
        desktop: true,
        value: "a\\b",
        selectionStart: 3,
        selectionEnd: 3,
      }),
    ).toEqual({ action: "submit" });
  });

  it("sends when a non-empty selection starts after a backslash", () => {
    expect(
      promptKeydownAction(key(), {
        desktop: true,
        value: "a\\bc",
        selectionStart: 2,
        selectionEnd: 4,
      }),
    ).toEqual({ action: "submit" });
  });

  it("ignores Enter while an IME is composing", () => {
    for (const desktop of [true, false]) {
      expect(
        promptKeydownAction(key({ isComposing: true }), { desktop }),
      ).toEqual({ action: "none" });
      expect(
        promptKeydownAction(key({ keyCode: 229 }), { desktop }),
      ).toEqual({ action: "none" });
      expect(
        promptKeydownAction(key({ ctrlKey: true, isComposing: true }), {
          desktop,
        }),
      ).toEqual({ action: "none" });
    }
  });

  it("leaves every other key and chord to the browser", () => {
    for (const event of [
      { key: "a" },
      { key: "Backspace" },
      { key: "c", ctrlKey: true },
    ]) {
      expect(promptKeydownAction(event, { desktop: true })).toEqual({
        action: "none",
      });
    }
    // Ctrl+Alt+Enter still submits, like the TUI's Ctrl check taking any Ctrl.
    expect(
      promptKeydownAction(key({ ctrlKey: true, altKey: true }), {
        desktop: true,
      }),
    ).toEqual({ action: "submit" });
  });
});
