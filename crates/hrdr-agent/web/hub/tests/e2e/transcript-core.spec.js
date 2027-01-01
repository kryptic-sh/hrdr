import { expect, test } from "@playwright/test";
import { makeSession, respondJson, sseFrame } from "../../scripts/hub-mock.mjs";

// A fixture transcript whose only rendering that needs a real implementation is
// (for this slice) the fenced code block: its coloured spans prove the shared
// WASM highlighter is loaded and running in the page.
const FIXTURE_CODE = "fn main() {\n    let answer = 42;\n    println!(\"{answer}\");\n}\n";
const FIXTURE_MARKDOWN = [
  "Here is the fixture:",
  "",
  "```rust",
  FIXTURE_CODE.trimEnd(),
  "```",
].join("\n");

function fixtureFrames() {
  return [
    sseFrame(1, "turn_start"),
    sseFrame(2, "text_delta", { text: FIXTURE_MARKDOWN }),
  ];
}

function collectErrors(page) {
  const errors = [];
  page.on("pageerror", (err) => errors.push(String(err)));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(msg.text());
  });
  return errors;
}

async function routeFixtureHub(pageOrContext) {
  let streamCalls = 0;
  await pageOrContext.route("**/api/**", async (route) => {
    const request = route.request();
    const pathname = new URL(request.url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") {
      return respondJson(route, [makeSession({ run_state: "idle" })]);
    }
    if (pathname === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: streamCalls === 1 ? fixtureFrames().join("") : "",
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });
}

test("loads the shared core wasm and highlights the fixture's code block", async ({
  page,
}) => {
  const errors = collectErrors(page);
  await page.addInitScript(() => {
    window.__cspViolations = [];
    document.addEventListener("securitypolicyviolation", (event) => {
      window.__cspViolations.push(event.violatedDirective + " " + event.blockedURI);
    });
  });
  const wasmResponses = [];
  page.on("response", (response) => {
    const path = new URL(response.url()).pathname;
    if (/^\/assets\/transcript_core_bg-[A-Za-z0-9_-]+\.wasm$/.test(path)) {
      wasmResponses.push({
        path,
        status: response.status(),
        contentType: response.headers()["content-type"] || "",
      });
    }
  });
  await routeFixtureHub(page);

  await page.goto("/");
  await expect(page.locator(".app")).toHaveAttribute("data-transcript-core", "ready");
  await expect(page.locator("#transcript-core-error")).toHaveCount(0);

  const code = page.locator(".msg-assistant pre > code.language-rust");
  await expect(code).toBeVisible();
  expect(await code.textContent()).toBe(FIXTURE_CODE);
  await expect
    .poll(() => code.locator("span").count(), {
      message: "expected the wasm highlighter to colour the fixture block",
    })
    .toBeGreaterThan(1);
  const spans = await code.locator("span").evaluateAll((elements) =>
    elements.map((element) => ({
      className: element.className,
      color: getComputedStyle(element).color,
    })),
  );
  const classes = new Set(spans.map((span) => span.className));
  expect(classes.size).toBeGreaterThan(1);
  for (const className of classes) {
    expect(className).toMatch(/^hl-[0-9a-f]{6}$/);
  }
  // Distinct classes resolve to distinct painted colours.
  expect(new Set(spans.map((span) => span.color)).size).toBeGreaterThan(1);

  expect(wasmResponses.length).toBeGreaterThan(0);
  expect(wasmResponses[0].status).toBe(200);
  expect(wasmResponses[0].contentType).toContain("application/wasm");
  expect(await page.evaluate(() => window.__cspViolations)).toEqual([]);
  expect(errors).toEqual([]);
});

test("serves the core from the service-worker cache across an offline reload", async ({
  page,
  context,
}) => {
  const errors = collectErrors(page);
  await routeFixtureHub(context);
  await page.goto("/");
  await expect(page.locator(".app")).toHaveAttribute("data-transcript-core", "ready");
  const onlineCode = page.locator(".msg-assistant pre > code.language-rust");
  await expect.poll(() => onlineCode.locator("span").count()).toBeGreaterThan(1);

  await page.evaluate(async () => {
    await navigator.serviceWorker.ready;
    for (let i = 0; i < 100 && !navigator.serviceWorker.controller; i += 1) {
      await new Promise((resolve) => setTimeout(resolve, 20));
    }
  });
  expect(await page.evaluate(() => navigator.serviceWorker.controller !== null)).toBe(true);

  const offlineAssets = [];
  page.on("response", (response) => {
    const path = new URL(response.url()).pathname;
    if (/^\/assets\/transcript_core(_bg)?-[A-Za-z0-9_-]+\.(js|wasm)$/.test(path)) {
      offlineAssets.push({
        path,
        status: response.status(),
        contentType: response.headers()["content-type"] || "",
        fromServiceWorker: response.fromServiceWorker(),
      });
    }
  });

  // Offline the app shell, the core's two hashed assets and the core's
  // instantiation are all answered from the service-worker cache.
  await context.setOffline(true);
  await page.reload();
  await expect(page.locator(".app")).toHaveAttribute("data-transcript-core", "ready");
  await expect(page.locator("#transcript-core-error")).toHaveCount(0);

  const glue = offlineAssets.find((asset) => asset.path.endsWith(".js"));
  const wasm = offlineAssets.find((asset) => asset.path.endsWith(".wasm"));
  expect(glue, "expected the offline reload to fetch the core's glue script").toBeTruthy();
  expect(wasm, "expected the offline reload to fetch the core's wasm module").toBeTruthy();
  expect(glue.status).toBe(200);
  expect(glue.contentType).toContain("text/javascript");
  expect(glue.fromServiceWorker).toBe(true);
  expect(wasm.status).toBe(200);
  expect(wasm.contentType).toContain("application/wasm");
  expect(wasm.fromServiceWorker).toBe(true);

  // The cached wasm bytes still compile while offline, and are the built module.
  const offlineModule = await page.evaluate(async (path) => {
    const response = await fetch(path);
    const bytes = await response.arrayBuffer();
    const module = await WebAssembly.compile(bytes);
    return {
      ok: response.ok,
      bytes: bytes.byteLength,
      compiled: module instanceof WebAssembly.Module,
    };
  }, wasm.path);
  expect(offlineModule.ok).toBe(true);
  expect(offlineModule.compiled).toBe(true);
  expect(offlineModule.bytes).toBeGreaterThan(1024);

  await context.setOffline(false);
  expect(errors).toEqual([]);
});

test("shows an explicit failure banner when the wasm module cannot be fetched", async ({
  page,
}) => {
  const consoleErrors = [];
  page.on("console", (msg) => {
    if (msg.type() === "error") consoleErrors.push(msg.text());
  });
  await routeFixtureHub(page);
  await page.route("**/assets/transcript_core_bg-*.wasm", (route) =>
    route.fulfill({
      status: 404,
      contentType: "application/json",
      body: '{"error":"not found"}',
    }),
  );

  await page.goto("/");
  await expect(page.locator(".app")).toHaveAttribute("data-transcript-core", "failed");
  const banner = page.locator("#transcript-core-error");
  await expect(banner).toBeVisible();
  await expect(banner).toHaveAttribute("role", "alert");
  await expect(banner).toContainText("The shared transcript core failed to load");
  await expect(banner).toContainText("HTTP 404");
  await expect(banner).toContainText("transcript_core_bg-");

  // There is no JavaScript stand-in for the core: nothing from the transcript
  // is folded, so the banner is the whole answer and only the page's own turn
  // divider (hub session state, not a transcript record) is on screen.
  await expect(page.locator(".transcript-item")).toHaveCount(1);
  await expect(page.locator(".transcript-item")).toHaveText("Turn started");
  await expect(page.locator(".msg-assistant")).toHaveCount(0);

  expect(
    consoleErrors.some((line) =>
      line.includes("hrdr hub: shared transcript core failed to load"),
    ),
  ).toBe(true);
});

test("shows an explicit failure banner when the glue script cannot be loaded", async ({
  page,
}) => {
  const errors = collectErrors(page);
  await routeFixtureHub(page);
  await page.route("**/assets/transcript_core-*.js", (route) =>
    route.fulfill({
      status: 404,
      contentType: "application/json",
      body: '{"error":"not found"}',
    }),
  );

  await page.goto("/");
  await expect(page.locator(".app")).toHaveAttribute("data-transcript-core", "failed");
  const banner = page.locator("#transcript-core-error");
  await expect(banner).toBeVisible();
  await expect(banner).toContainText("The shared transcript core failed to load");
  await expect(banner).toContainText("could not load the module script");

  await expect(page.locator(".transcript-item")).toHaveCount(1);
  await expect(page.locator(".transcript-item")).toHaveText("Turn started");
  await expect(page.locator(".msg-assistant")).toHaveCount(0);
  expect(
    errors.some((line) => line.includes("shared transcript core failed to load")),
  ).toBe(true);
});

// A transcript with one bounded run of thinking and a tool call between two
// chat turns, so the shared core's grouping shows in the page.
function sectionFrames() {
  return [
    sseFrame(1, "turn_start"),
    sseFrame(2, "reasoning_delta", { text: "think it through" }),
    sseFrame(3, "tool_start", { id: "t1", name: "shell", args: '{"command":"echo hi"}' }),
    sseFrame(4, "tool_output", { id: "t1", chunk: "hi\n" }),
    sseFrame(5, "tool_end", { id: "t1", name: "shell", ok: true, result: "hi\n" }),
    sseFrame(6, "text_delta", { text: "all done" }),
  ];
}

test("renders the core's activity section, and a reload replays the same rows", async ({
  page,
  context,
}) => {
  const errors = collectErrors(page);
  await context.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") {
      return respondJson(route, [makeSession({ run_state: "running" })]);
    }
    if (pathname === "/api/sessions/hs_a/stream") {
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: sectionFrames().join(""),
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  const renderedRows = () =>
    page
      .locator(".transcript-item")
      .evaluateAll((rows) =>
        rows.map((row) => row.textContent.replace(/\s+/g, " ").trim()),
      );

  await page.goto("/");
  await expect(page.locator(".app")).toHaveAttribute("data-transcript-core", "ready");
  // The summary line and the grouping are the shared core's, not the page's.
  const summary = page.locator(".activity-section .activity-summary");
  await expect(summary).toHaveText("Thought for 0s · Ran 1 command");
  // A section starts collapsed, as the TUI's does: the summary line alone.
  await expect(summary).toHaveAttribute("aria-expanded", "false");
  await expect(page.locator(".activity-members")).toHaveCount(0);
  await expect(page.locator(".msg-assistant")).toHaveText("all done");

  // One click lists the members; a fold and a second click bring them back.
  await summary.click();
  await expect(summary).toHaveAttribute("aria-expanded", "true");
  await expect(page.locator(".activity-members .reasoning-body")).toHaveText(
    "think it through",
  );
  await expect(page.locator(".activity-members .tool-card .tool-badge")).toHaveText("ok");
  const live = await renderedRows();
  expect(live).toHaveLength(3);

  // The reader folds the section away and back on the core's summary line.
  await summary.click();
  await expect(page.locator(".activity-members")).toHaveCount(0);
  await summary.click();
  await expect(page.locator(".activity-members .tool-card")).toHaveCount(1);

  // A reload replays the ring into a fresh page: the shared core folds it into
  // the same rows, and the section starts collapsed again.
  await page.reload();
  await expect(page.locator(".app")).toHaveAttribute("data-transcript-core", "ready");
  await expect(summary).toHaveText("Thought for 0s · Ran 1 command");
  await expect(summary).toHaveAttribute("aria-expanded", "false");
  await summary.click();
  await expect(page.locator(".msg-assistant")).toHaveText("all done");
  expect(await renderedRows()).toEqual(live);
  expect(errors).toEqual([]);
});
