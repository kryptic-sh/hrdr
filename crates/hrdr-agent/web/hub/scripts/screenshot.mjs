// Capture the hub PWA's desktop view into docs/images/hub.png.
//
// Usage: node scripts/screenshot.mjs
//
// Serves the built dist/ with serve-dist.mjs (no build step), answers the hub
// API with fixed data so every capture is the same, and screenshots the
// rendered page from headless Chromium at a desktop viewport. Re-run after a
// user-facing hub change and commit the updated image.

import { spawn } from "node:child_process";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "@playwright/test";
import { makeSession, respondJson, sseFrame } from "./hub-mock.mjs";

const HUB_DIR = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const SERVE_SCRIPT = path.join(HUB_DIR, "scripts", "serve-dist.mjs");
const OUT_PATH = path.resolve(HUB_DIR, "../../../../docs/images/hub.png");
const PORT = Number(process.env.PORT || 4173);
const BASE_URL = `http://127.0.0.1:${PORT}/`;
const VIEWPORT = { width: 1280, height: 800 };

// The sessions the capture's sidebar shows; `hs_a` is the one whose transcript
// is streamed below.
const SESSIONS = [
  makeSession({
    session_name: "fix-retry-backoff",
    machine: "buildbox",
    run_state: "running",
    provider: "go",
    model: "deepseek-v4.1-flash",
    cwd: "/home/dev/hrdr",
  }),
  makeSession({
    hub_session_id: "hs_b",
    session_id: "sess-b",
    session_name: "docs-pass",
    machine: "laptop",
    node_fingerprint: "sha256:" + "b".repeat(64),
    run_state: "idle",
    provider: "go",
    model: "deepseek-v4.1-flash",
    cwd: "/home/dev/docs",
  }),
];

const FRAMES = [
  sseFrame(1, "turn_start"),
  sseFrame(2, "user_message", {
    text: "The retry backoff test fails intermittently on CI. Find the cause.",
  }),
  sseFrame(3, "reasoning_delta", {
    text: "Read the retry module and compare it with the failing assertion.",
  }),
  sseFrame(4, "text_delta", {
    text: [
      "I read `crates/hrdr-llm/src/retry.rs`. The backoff is computed from the",
      "**attempt index before** it is incremented, so the first retry waits",
      "`0ms`:",
      "",
      "- first retry: `0ms`",
      "- second retry: `100ms`",
      "",
      "I'll fix the ordering and re-run the test.",
    ].join("\n"),
  }),
  sseFrame(5, "tool_start", {
    id: "t1",
    name: "shell",
    args: JSON.stringify({ command: "cargo test -p hrdr-llm retry" }),
  }),
  sseFrame(6, "tool_output", {
    id: "t1",
    chunk:
      "running 1 test\n" +
      "test backoff_scales_with_attempt ... ok\n" +
      "\n" +
      "test result: ok. 1 passed; 0 failed\n",
  }),
  sseFrame(7, "tool_end", {
    id: "t1",
    name: "shell",
    ok: true,
    result: "test result: ok. 1 passed; 0 failed",
  }),
  sseFrame(8, "usage", {
    prompt_tokens: 12480,
    completion_tokens: 812,
    cost_usd: 0.0182,
    session_cost_usd: 0.4137,
  }),
];

const STREAM_URL = "/api/sessions/" + SESSIONS[0].hub_session_id + "/stream";
const STREAM_BODY = FRAMES.join("");

// Waits for the child's own "listening" line: an HTTP poll alone would accept
// a foreign process that already holds the port while the child dies on
// EADDRINUSE.
function waitForListening(child, timeoutMs) {
  return new Promise((resolve, reject) => {
    let output = "";
    const timer = setTimeout(() => {
      reject(new Error(`serve-dist.mjs did not report listening within ${timeoutMs} ms`));
    }, timeoutMs);
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      output += chunk;
      if (output.includes("Serving hrdr hub PWA dist at")) {
        clearTimeout(timer);
        resolve();
      }
    });
    child.once("error", (err) => {
      clearTimeout(timer);
      reject(err);
    });
    child.once("exit", (code, signal) => {
      clearTimeout(timer);
      reject(
        new Error(
          `serve-dist.mjs exited (${signal ? "signal " + signal : "code " + code}) before listening`,
        ),
      );
    });
  });
}

// The child listens on the port this script fetches, whatever the caller set.
const server = spawn(process.execPath, [SERVE_SCRIPT], {
  stdio: ["ignore", "pipe", "inherit"],
  env: { ...process.env, PORT: String(PORT) },
});

// The transcript windows its rows and measures them over a frame or two after
// a change; a capture taken mid-measure shifts the scroll position (and its
// scrollbar) by a pixel. Wait until the measured geometry stops changing.
async function waitForSettledLayout(page, intervalMs = 50, needed = 10, tries = 100) {
  let previous = null;
  let stable = 0;
  for (let attempt = 0; attempt < tries && stable < needed; attempt += 1) {
    const geometry = await page.evaluate(() => {
      const transcript = document.querySelector("#transcript");
      const rows = Array.from(transcript.querySelectorAll(".transcript-item"));
      const last = rows[rows.length - 1];
      return [
        transcript.scrollHeight,
        transcript.scrollTop,
        transcript.clientHeight,
        rows.length,
        last ? last.getBoundingClientRect().height : 0,
      ].join(",");
    });
    if (geometry === previous) {
      stable += 1;
    } else {
      stable = 0;
      previous = geometry;
    }
    await page.waitForTimeout(intervalMs);
  }
  if (stable < needed) {
    throw new Error("transcript layout did not settle before the capture");
  }
}

let browser;
try {
  await waitForListening(server, 30_000);
  const shell = await fetch(BASE_URL);
  if (!shell.ok) {
    throw new Error(`${BASE_URL} answered ${shell.status} — is dist/ built?`);
  }
  // Partial rasterization repaints clipped sub-rects, and its edge
  // anti-aliasing differs by a level between runs; a full-tile raster keeps
  // the PNG byte-identical.
  browser = await chromium.launch({ args: ["--disable-partial-raster"] });
  const context = await browser.newContext({ viewport: VIEWPORT });
  const page = await context.newPage();

  // The mocked stream stays open so the capture shows the steady "Live" badge:
  // a routed response always ends, which would cycle the badge's reconnect
  // state, so the stream fetch is answered from an in-page ReadableStream.
  await page.addInitScript(
    ({ pathname, body }) => {
      const originalFetch = window.fetch.bind(window);
      window.fetch = (input, init) => {
        const url = typeof input === "string" ? input : input.url;
        if (new URL(url, location.href).pathname === pathname) {
          const encoder = new TextEncoder();
          const stream = new ReadableStream({
            start(controller) {
              controller.enqueue(encoder.encode(body));
            },
          });
          return Promise.resolve(
            new Response(stream, {
              status: 200,
              headers: { "Content-Type": "text/event-stream" },
            }),
          );
        }
        return originalFetch(input, init);
      };
    },
    { pathname: STREAM_URL, body: STREAM_BODY },
  );

  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") return respondJson(route, SESSIONS);
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto(BASE_URL);
  // Activity sections arrive collapsed, as the TUI's do: the reader lists one
  // with a click on its summary, so click each before the member cards exist.
  await page.locator(".activity-summary").first().waitFor();
  for (const summary of await page.locator(".activity-summary").all()) {
    await summary.click();
  }
  await page.locator(".tool-card").first().waitFor();
  await page.locator(".tool-badge").first().waitFor();
  // The session's usage readout: the strip under the composer.
  await page.locator("#usage-status").waitFor();
  await page.locator("#stream-badge", { hasText: "Live" }).waitFor();
  // Open the collapsed cards so the capture shows the reasoning text and the
  // tool's command and output rather than only their summaries.
  for (const selector of [".reasoning-card", ".tool-card"]) {
    await page.locator(selector).first().evaluate((el) => {
      el.open = true;
    });
  }
  await page.locator(".reasoning-body").waitFor();
  await page.locator(".tool-pre").first().waitFor();
  await page.locator("#prompt-input").fill("Summarise the diff and run the full suite.");
  // A focused textarea blinks its caret, which would make the capture differ
  // from run to run.
  await page.locator("#prompt-input").evaluate((el) => el.blur());
  await waitForSettledLayout(page);
  await page.screenshot({ path: OUT_PATH, animations: "disabled" });
  console.log(`wrote ${path.relative(HUB_DIR, OUT_PATH)}`);
} finally {
  await browser?.close();
  server.kill();
}
