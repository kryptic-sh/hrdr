import { describe, expect, it } from "vitest";
import { createDraftStore } from "../src/lib/drafts.js";

describe("createDraftStore", () => {
  it("stores and restores one draft per session id", () => {
    const drafts = createDraftStore();
    expect(drafts.textFor("hs_a")).toBe("");
    drafts.store("hs_a", "alpha text");
    drafts.store("hs_b", "beta text");
    expect(drafts.textFor("hs_a")).toBe("alpha text");
    expect(drafts.textFor("hs_b")).toBe("beta text");
  });

  it("overwrites a session's draft when it is stored again", () => {
    const drafts = createDraftStore();
    drafts.store("hs_a", "first");
    drafts.store("hs_a", "second");
    expect(drafts.textFor("hs_a")).toBe("second");
  });

  it("clear only blanks the sent session's draft", () => {
    const drafts = createDraftStore();
    drafts.store("hs_a", "alpha text");
    drafts.store("hs_b", "beta text");
    drafts.clear("hs_a");
    expect(drafts.textFor("hs_a")).toBe("");
    expect(drafts.textFor("hs_b")).toBe("beta text");
  });

  it("reset clears every draft", () => {
    const drafts = createDraftStore();
    drafts.store("hs_a", "alpha text");
    drafts.store("hs_b", "beta text");
    drafts.reset();
    expect(drafts.textFor("hs_a")).toBe("");
    expect(drafts.textFor("hs_b")).toBe("");
  });
});
