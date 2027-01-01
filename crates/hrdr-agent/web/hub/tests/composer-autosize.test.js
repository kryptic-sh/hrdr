import { describe, expect, it } from "vitest";
import { composerHeight, fitComposer } from "../src/lib/composer-autosize.js";

describe("composerHeight", () => {
  it("adds the borders to scrollHeight", () => {
    expect(composerHeight(110, 2, { minHeight: 58, maxHeight: 180 })).toBe(112);
  });

  it("never goes below the min height", () => {
    expect(composerHeight(20, 2, { minHeight: 58, maxHeight: 180 })).toBe(58);
  });

  it("never goes past the max height", () => {
    expect(composerHeight(400, 2, { minHeight: 58, maxHeight: 180 })).toBe(180);
  });

  it("leaves a height alone when the stylesheet sets no limits", () => {
    expect(composerHeight(42, 2)).toBe(44);
  });
});

describe("fitComposer", () => {
  function textarea(scrollHeight, { minHeight, maxHeight } = {}) {
    const el = document.createElement("textarea");
    if (minHeight) el.style.minHeight = minHeight;
    if (maxHeight) el.style.maxHeight = maxHeight;
    el.style.borderTopWidth = "1px";
    el.style.borderBottomWidth = "1px";
    Object.defineProperty(el, "scrollHeight", {
      configurable: true,
      get: () => scrollHeight,
    });
    return el;
  }

  it("fits the box to its content between the stylesheet's min and max", () => {
    const el = textarea(120, { minHeight: "58px", maxHeight: "180px" });
    fitComposer(el);
    expect(el.style.height).toBe("122px");
  });

  it("clamps a short draft at the min height", () => {
    const el = textarea(20, { minHeight: "58px", maxHeight: "180px" });
    fitComposer(el);
    expect(el.style.height).toBe("58px");
  });

  it("clamps a long draft at the max height", () => {
    const el = textarea(600, { minHeight: "58px", maxHeight: "180px" });
    fitComposer(el);
    expect(el.style.height).toBe("180px");
  });
});
