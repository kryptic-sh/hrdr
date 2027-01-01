// @vitest-environment node
import { describe, expect, it } from "vitest";
import { Transcript } from "../wasm/transcript_core.js";
import { foldCase, readGoldenCases } from "./golden-parity.js";

// The drift guard: the same golden cases the native core test folds
// (crates/hrdr-transcript/src/parity_tests.rs), folded through the built WASM
// module the PWA loads, and compared with the same expected views.
describe("the shared golden parity fixtures through the WASM core", () => {
  it("folds every case to the view the native core's test pins", () => {
    const cases = readGoldenCases();
    for (const item of cases) {
      expect(foldCase(Transcript, item), item.name).toEqual(item.expected);
    }
  });

  it("covers a live event log and a restored record log", () => {
    const cases = readGoldenCases();
    expect(cases.some((item) => item.events)).toBe(true);
    expect(cases.some((item) => item.records)).toBe(true);
  });
});
