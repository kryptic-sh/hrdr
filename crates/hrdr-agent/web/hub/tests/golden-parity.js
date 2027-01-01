// The shared golden parity fixtures, read from the transcript core crate:
// `crates/hrdr-transcript/src/golden_parity.json` holds canonical event logs
// and durable record logs beside the view model the core builds from them.
//
// The core's own test (`crates/hrdr-transcript/src/parity_tests.rs`) folds every
// case natively. The hub folds the same cases through the built WebAssembly
// module — in Node (`tests/transcript-parity.test.js`) and in the browser that
// serves the PWA's dist (`tests/e2e/transcript-parity.spec.js`) — so a change
// to the core's structure, grouping, timings, tool/file counts or summary line
// that reaches one frontend and not the other fails. The boundary this guards
// is documented in `docs/transcript-core.md`.
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const FIXTURE_PATH = fileURLToPath(
  new URL("../../../../hrdr-transcript/src/golden_parity.json", import.meta.url),
);

/** The golden cases: `{ name, events|records, fallback_time_ms, expected }`. */
export function readGoldenCases() {
  const fixture = JSON.parse(readFileSync(FIXTURE_PATH, "utf8"));
  if (!Array.isArray(fixture.cases) || fixture.cases.length === 0) {
    throw new Error("golden_parity.json holds no cases");
  }
  return fixture.cases;
}

/**
 * The view one golden case folds to through one `Transcript` (the wasm-bindgen
 * class): its entries and activity sections, plus the fold's skipped lines and
 * cost for a record log, which only the record path reports.
 *
 * This function is also evaluated in the browser by the parity spec (its
 * source is passed into the page), so it must stay self-contained: no imports,
 * no host bindings.
 */
export function foldCase(Transcript, item) {
  const transcript = new Transcript();
  try {
    if (item.events) {
      for (const event of item.events) {
        transcript.apply(JSON.stringify(event));
      }
      const view = JSON.parse(transcript.view());
      return { entries: view.entries, sections: view.sections };
    }
    const view = JSON.parse(
      transcript.fold(item.records.join("\n"), item.fallback_time_ms),
    );
    return {
      entries: view.entries,
      sections: view.sections,
      skipped: view.skipped,
      cost: view.cost,
    };
  } finally {
    transcript.free();
  }
}
