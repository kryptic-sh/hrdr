import { readdirSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";
import { foldCase, readGoldenCases } from "../golden-parity.js";

// The drift guard in the browser: the same golden cases the native core test
// and the Node test fold (crates/hrdr-transcript/src/golden_parity.json), folded
// by the WebAssembly module the built PWA actually serves.
const HUB_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");

// The built dist names its transcript-core assets by content hash, so the
// browser loads whatever `node scripts/build.mjs` emitted.
function distAsset(pattern) {
  const name = readdirSync(path.join(HUB_ROOT, "dist", "assets")).find((file) =>
    pattern.test(file),
  );
  if (!name) {
    throw new Error(`dist/assets holds no ${pattern}`);
  }
  return "/assets/" + name;
}

test("folds the shared golden parity fixtures on the served core", async ({
  page,
}) => {
  const cases = readGoldenCases();
  const glue = distAsset(/^transcript_core-[\w-]+\.js$/);
  const wasm = distAsset(/^transcript_core_bg-[\w-]+\.wasm$/);

  // A page of the hub's own origin with nothing else on it: no PWA, no service
  // worker, only the served module the fixtures are folded through.
  await page.route("**/parity.html", (route) =>
    route.fulfill({
      contentType: "text/html",
      body: "<!doctype html><html><body></body></html>",
    }),
  );
  await page.goto("/parity.html");

  // `foldCase` runs unchanged inside the page (its source is inlined), so the
  // browser and Node folds cannot drift apart. The glue takes the module as an
  // initialiser input rather than the deprecated string path (the same shape
  // the hub's own loader hands it in `src/lib/transcript-core.js`).
  const observed = await page.evaluate(`(async () => {
    const core = await import(${JSON.stringify(glue)});
    await core.default({ module_or_path: ${JSON.stringify(wasm)} });
    const foldCase = ${foldCase.toString()};
    return ${JSON.stringify(cases)}.map((item) => foldCase(core.Transcript, item));
  })()`);

  observed.forEach((view, index) => {
    expect(view, cases[index].name).toEqual(cases[index].expected);
  });
});
