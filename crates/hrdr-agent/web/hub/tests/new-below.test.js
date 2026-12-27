import { describe, expect, it } from "vitest";
import { createNewBelowState } from "../src/lib/new-below.svelte.js";

describe('"↓ New" button state', () => {
  it("starts hidden and marks only while the reader is scrolled up", () => {
    const state = createNewBelowState();
    expect(state.isVisible()).toBe(false);

    // At the bottom there is nothing new below to mark.
    state.note(true);
    expect(state.isVisible()).toBe(false);

    // Scrolled up: content that lands is what the button offers.
    state.note(false);
    expect(state.isVisible()).toBe(true);
    state.note(false);
    expect(state.isVisible()).toBe(true);
  });

  it("jumping, scrolling down, the bottom and a reset all dismiss it", () => {
    for (const transition of ["jump", "scrolledDown", "atBottom", "reset"]) {
      const state = createNewBelowState();
      state.note(false);
      expect(state.isVisible()).toBe(true);
      state[transition]();
      expect(state.isVisible()).toBe(false);
    }
  });

  it("comes back for new content only after a dismissal", () => {
    const state = createNewBelowState();
    state.note(false);
    state.scrolledDown();
    expect(state.isVisible()).toBe(false);
    state.note(false);
    expect(state.isVisible()).toBe(true);
  });

  it("keeps one state per instance", () => {
    const first = createNewBelowState();
    const second = createNewBelowState();
    first.note(false);
    expect(first.isVisible()).toBe(true);
    expect(second.isVisible()).toBe(false);
  });
});
