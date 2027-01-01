import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";
import { E1, makeSession, respondJson, sseFrame } from "../../scripts/hub-mock.mjs";

const HUB_DIR = path.dirname(path.dirname(path.dirname(fileURLToPath(import.meta.url))));
const DIST_DIR = path.join(HUB_DIR, "dist");
const BASE_URL = "http://127.0.0.1:4173/";
const AUTH_COOKIE_NAME = "hrdr_hub_token";

async function setAuthTokenCookie(context, token) {
  await context.addCookies([
    { name: AUTH_COOKIE_NAME, value: token, url: BASE_URL, sameSite: "Strict" },
  ]);
}

async function authTokenCookies(context) {
  return (await context.cookies()).filter((cookie) => cookie.name === AUTH_COOKIE_NAME);
}

function controlFrame(payload) {
  return "event: hrdr-control\ndata: " + JSON.stringify(payload) + "\n\n";
}

function builtShellPaths() {
  const entries = fs.readdirSync(DIST_DIR, { recursive: true });
  const assets = entries
    .map((entry) => String(entry).split(path.sep).join("/"))
    .filter((entry) => entry.startsWith("assets/"))
    .map((entry) => "/" + entry)
    .sort();
  return [
    "/",
    "/index.html",
    "/manifest.webmanifest",
    "/icon-180.png",
    "/icon-192.png",
    "/icon-512.png",
    ...assets,
  ];
}

test("renders live transcript, tool cards, ask replies, prompts and cancel", async ({ page }) => {
  const pageErrors = [];
  page.on("pageerror", (err) => pageErrors.push(String(err)));
  page.on("console", (msg) => {
    if (msg.type() === "error") pageErrors.push(msg.text());
  });

  let askReplied = false;
  let streamCalls = 0;
  const posts = { ask: [], prompt: [], cancel: [] };
  const frames = [
    controlFrame({
      type: "gap",
      stream_epoch: E1,
      from_seq: 5,
      to_seq: 9,
      oldest_seq: 10,
      latest_seq: 12,
    }),
    sseFrame(1, "turn_start"),
    sseFrame(2, "reasoning_delta", { text: "think it through" }),
    sseFrame(3, "text_delta", { text: "Hello " }),
    sseFrame(4, "text_delta", { text: "E2E" }),
    sseFrame(5, "tool_start", { id: "t1", name: "read", args: '{"path":"README.md"}' }),
    sseFrame(6, "tool_output", { id: "t1", chunk: "line one\n" }),
    sseFrame(7, "tool_output", { id: "t1", chunk: "line two" }),
    sseFrame(8, "tool_end", { id: "t1", name: "read", ok: true, result: "file body" }),
    sseFrame(9, "notice", { message: "heads up" }),
    sseFrame(10, "ask_prompt", {
      request_id: "req1",
      question: "Pick one",
      options: ["A", "B"],
    }),
    sseFrame(11, "usage", {
      prompt_tokens: 10,
      completion_tokens: 5,
      cost_usd: 0.01234,
      session_cost_usd: 0.5,
    }),
  ];
  const streamRequestHeaders = [];

  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const pathname = new URL(request.url()).pathname;
    if (pathname === "/api/auth") {
      return respondJson(route, { mode: "bearer" });
    }
    if (pathname === "/api/sessions") {
      return respondJson(route, [
        makeSession({ run_state: askReplied ? "running" : "idle" }),
      ]);
    }
    if (pathname === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      streamRequestHeaders.push(request.headers());
      if (streamCalls === 1) {
        return route.fulfill({
          status: 200,
          headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
          body: frames.join(""),
        });
      }
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: "",
      });
    }
    if (pathname === "/api/sessions/hs_a/ask/req1") {
      posts.ask.push(request.postDataJSON());
      askReplied = true;
      return respondJson(route, { ok: true });
    }
    if (pathname === "/api/sessions/hs_a/prompt") {
      posts.prompt.push(request.postDataJSON());
      return respondJson(route, { ok: true });
    }
    if (pathname === "/api/sessions/hs_a/cancel") {
      posts.cancel.push({ method: request.method() });
      return respondJson(route, { ok: true });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect(page.getByText("Hello E2E")).toBeVisible();
  // Both activity sections arrive collapsed: the reader lists them.
  await expect(page.locator(".activity-summary")).toHaveCount(2);
  for (const summary of await page.locator(".activity-summary").all()) {
    await summary.click();
  }
  await expect(page.locator(".reasoning-body")).toHaveText("think it through");
  await expect(page.getByText("missed 5 events")).toBeVisible();
  await expect(page.locator(".tool-card")).toContainText("read");
  await expect(page.locator(".tool-card .tool-headline")).toHaveText("README.md");
  await expect(page.locator(".tool-card")).not.toContainText('{"path"');
  // The shared core's tool entry holds the call's end result, not the chunks
  // it streamed before it.
  await expect(page.locator(".tool-card")).toContainText("file body");
  await expect(page.locator(".tool-card")).not.toContainText("line one");
  await expect(page.locator(".tool-badge")).toHaveText("ok");
  await expect(page.getByText("heads up")).toBeVisible();
  await expect(page.getByText("in: 10 · out: 5 · turn: $0.0123 · session: $0.5000")).toBeVisible();
  await expect(page.locator("#active-title")).toContainText("alpha · box");

  await page.getByRole("button", { name: "1. A" }).click();
  await expect(page.locator(".interactive-status")).toHaveText("Answered here: A");
  expect(posts.ask).toEqual([{ option: 0, chat_about_it: false }]);
  await expect(page.locator("#cancel-btn")).toBeVisible();
  await expect(page.locator("#steer-toggle")).toHaveCount(0);

  await page.locator("#prompt-input").fill("follow up");
  await page.getByRole("button", { name: "Send" }).click();
  await expect(page.getByText("follow up", { exact: true })).toBeVisible();
  expect(posts.prompt).toEqual([{ text: "follow up" }]);
  await expect(page.locator("#prompt-input")).toHaveValue("");

  await page.locator("#cancel-btn").click();
  await expect.poll(() => posts.cancel.length).toBe(1);
  expect(posts.cancel).toEqual([{ method: "POST" }]);
  expect(pageErrors).toEqual([]);
});

test("says that a failed turn waits and stops the retries", async ({ page }) => {
  const note = "failed turn: next try 14:32 (UTC+08:00)";
  const cancels = [];
  let streamCalls = 0;
  await page.route("**/api/**", async (route) => {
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
        body:
          streamCalls === 1
            ? sseFrame(1, "status_update", { run_state: "idle", detail: note })
            : "",
      });
    }
    if (pathname === "/api/sessions/hs_a/cancel") {
      cancels.push(request.method());
      return respondJson(route, { ok: true });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect(page.locator("#failed-turn")).toHaveText(note);
  await page.getByRole("button", { name: "Don't retry" }).click();
  await expect.poll(() => cancels).toEqual(["POST"]);
});

test("marks a queued prompt and clears it when its turn starts", async ({ page }) => {
  let streamCalls = 0;
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const pathname = new URL(request.url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") {
      return respondJson(route, [makeSession({ run_state: "running" })]);
    }
    if (pathname === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body:
          streamCalls === 1
            ? sseFrame(1, "status_update", {
                run_state: "running",
                queued: [
                  { text: "typed mid-turn", origin: "user" },
                  { text: "from a peer", origin: "peer" },
                ],
              })
            : sseFrame(2, "status_update", { run_state: "running", queued: [] }),
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  const queued = page.locator(".msg-queued");
  await expect(queued).toHaveCount(2);
  await expect(queued.nth(0).locator(".queued-badge")).toHaveText("Queued");
  await expect(queued.nth(0)).toContainText("typed mid-turn");
  await expect(queued.nth(1).locator(".queued-badge")).toHaveText("Queued peer");
  // A prompt the user did not write never wears the prompt look.
  await expect(queued.nth(0)).toHaveClass(/queued-user/);
  await expect(queued.nth(1)).toHaveClass(/queued-notice/);
  // The reconnect carries the status that drains them: the turn started.
  await expect(queued).toHaveCount(0);
});

test("preserves the transcript across offline and resumes the stream with Last-Event-ID", async ({
  page,
}) => {
  let streamCalls = 0;
  const streamHeaders = [];
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const pathname = new URL(request.url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") return respondJson(route, [makeSession()]);
    if (pathname === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      streamHeaders.push(request.headers());
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body:
          streamCalls === 1
            ? sseFrame(1, "text_delta", { text: "kept while offline" })
            : "",
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect(page.getByText("kept while offline")).toBeVisible();
  expect(streamHeaders[0]["last-event-id"]).toBeUndefined();

  await page.evaluate(() => window.dispatchEvent(new Event("offline")));
  await expect(page.locator("#stream-badge")).toHaveText("Offline");
  await expect(page.locator('[data-kind="offline"]')).toHaveText(
    "This browser is offline, so sending is off until the connection returns. The transcript is preserved and the stream will resume when it does.",
  );
  await expect(page.getByText("kept while offline")).toBeVisible();

  await page.evaluate(() => window.dispatchEvent(new Event("online")));
  await expect.poll(() => streamCalls).toBeGreaterThanOrEqual(2);
  expect(streamHeaders[1]["last-event-id"]).toBe(E1 + ":1");
  await expect(page.getByText("kept while offline")).toBeVisible();
  await expect(page.locator('[data-kind="offline"]')).toHaveCount(0);
});

test("shows Tailscale retry UX and clears a stored bearer token", async ({
  page,
  context,
}) => {
  await page.addInitScript(() => {
    sessionStorage.setItem("hrdr_hub_token", "stale-token");
  });
  await setAuthTokenCookie(context, "stale-token");
  let authCalls = 0;
  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") {
      authCalls += 1;
      return respondJson(route, { mode: "tailscale" });
    }
    if (pathname === "/api/sessions") return respondJson(route, { error: "unauthorized" }, 401);
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect(page.locator("#auth-overlay")).toHaveClass(/visible/);
  await expect(page.locator("#auth-title")).toHaveText("Tailscale authentication required");
  const description = await page.locator("#auth-description").textContent();
  for (const copy of [
    "tailscale serve or a trusted local proxy",
    "allowed Tailscale account",
    "bearer tokens are not used",
    "sign out through Tailscale",
  ]) {
    expect(description).toContain(copy);
  }
  await expect(page.locator("#auth-token-fields")).toBeHidden();
  await expect(page.locator("#auth-connect-btn")).toBeHidden();
  await expect(page.locator("#auth-retry-btn")).toBeVisible();
  await expect(page.locator("#signout-btn")).toBeHidden();
  await expect(page.locator("#auth-error")).toHaveText(
    "Tailscale authentication failed. Sign in with the allowed account and retry.",
  );
  expect(await page.evaluate(() => sessionStorage.getItem("hrdr_hub_token"))).toBeNull();
  expect(await page.evaluate(() => document.cookie)).not.toContain("hrdr_hub_token");
  expect(await authTokenCookies(context)).toEqual([]);

  const before = authCalls;
  await page.locator("#auth-retry-btn").click();
  await expect.poll(() => authCalls).toBeGreaterThan(before);
  await expect(page.locator("#auth-overlay")).toHaveClass(/visible/);
});

test("bearer token sign-in unlocks sessions, persists the cookie and sign-out clears local state", async ({
  page,
  context,
}) => {
  const sessionRequests = [];
  let streamAuthHeader = null;
  await context.route("**/api/**", async (route) => {
    const request = route.request();
    const pathname = new URL(request.url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") {
      sessionRequests.push(request.headers());
      if (request.headers().authorization !== "Bearer good-token") {
        return respondJson(route, { error: "unauthorized" }, 401);
      }
      return respondJson(route, [makeSession()]);
    }
    if (pathname === "/api/sessions/hs_a/stream") {
      streamAuthHeader = request.headers().authorization;
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: "",
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect(page.locator("#auth-overlay")).toHaveClass(/visible/);
  await expect(page.locator("#auth-title")).toHaveText("Sign in to hrdr hub");
  await expect(page.locator("#auth-error")).toHaveText("");
  await expect(page.locator("#auth-token-fields")).toBeVisible();
  await expect(page.locator("#auth-connect-btn")).toBeVisible();
  await expect(page.locator("#auth-retry-btn")).toBeHidden();
  expect(sessionRequests[0].authorization).toBeUndefined();

  await page.locator("#auth-token-input").fill("good-token");
  await page.locator("#auth-connect-btn").click();
  await expect(page.locator(".session-name", { hasText: "alpha" })).toBeVisible();
  await expect(page.locator("#auth-overlay")).not.toHaveClass(/visible/);
  await expect(page.locator("#signout-btn")).toBeVisible();
  expect(await page.evaluate(() => sessionStorage.getItem("hrdr_hub_token"))).toBeNull();
  expect(await page.evaluate(() => document.cookie)).toContain("hrdr_hub_token=good-token");
  const cookies = await authTokenCookies(context);
  expect(cookies).toHaveLength(1);
  expect(cookies[0].value).toBe("good-token");
  expect(cookies[0].path).toBe("/");
  expect(cookies[0].httpOnly).toBe(false);
  expect(cookies[0].sameSite).toBe("Strict");
  expect(cookies[0].secure).toBe(false);
  const maxAgeSecs = cookies[0].expires - Date.now() / 1000;
  expect(maxAgeSecs).toBeGreaterThan(29 * 24 * 60 * 60);
  expect(maxAgeSecs).toBeLessThan(31 * 24 * 60 * 60);
  await expect.poll(() => streamAuthHeader).toBe("Bearer good-token");

  // A new tab in the same browser context (an installed-app start, too) boots
  // signed in from the cookie alone.
  const secondPage = await context.newPage();
  await secondPage.goto("/");
  await expect(secondPage.locator(".session-name", { hasText: "alpha" })).toBeVisible();
  await expect(secondPage.locator("#auth-overlay")).not.toHaveClass(/visible/);
  await expect(secondPage.locator("#signout-btn")).toBeVisible();
  expect(await secondPage.evaluate(() => sessionStorage.getItem("hrdr_hub_token"))).toBeNull();
  expect(sessionRequests[sessionRequests.length - 1].authorization).toBe(
    "Bearer good-token",
  );
  await secondPage.close();

  await page.locator("#signout-btn").click();
  await expect(page.locator("#auth-overlay")).toHaveClass(/visible/);
  await expect(page.locator("#auth-error")).toHaveText("");
  await expect(page.locator("#auth-token-fields")).toBeVisible();
  await expect(page.locator("#signout-btn")).toBeHidden();
  await expect(page.getByText("No sessions connected yet. Run /remote-control on in any hrdr session.")).toBeVisible();
  expect(await page.evaluate(() => sessionStorage.getItem("hrdr_hub_token"))).toBeNull();
  expect(await page.evaluate(() => document.cookie)).not.toContain("hrdr_hub_token");
  expect(await authTokenCookies(context)).toEqual([]);
});

test("a stale bearer cookie shows the login prompt and is cleared", async ({
  page,
  context,
}) => {
  const sessionAuthorizations = [];
  await context.route("**/api/**", async (route) => {
    const request = route.request();
    const pathname = new URL(request.url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") {
      sessionAuthorizations.push(request.headers().authorization);
      if (request.headers().authorization !== "Bearer good-token") {
        return respondJson(route, { error: "unauthorized" }, 401);
      }
      return respondJson(route, [makeSession()]);
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });
  await setAuthTokenCookie(context, "stale-token");

  await page.goto("/");
  await expect(page.locator("#auth-overlay")).toHaveClass(/visible/);
  await expect(page.locator("#auth-title")).toHaveText("Sign in to hrdr hub");
  await expect(page.locator("#auth-error")).toHaveText(
    "Invalid or expired bearer token.",
  );
  await expect(page.locator("#auth-token-fields")).toBeVisible();
  await expect(page.locator("#signout-btn")).toBeHidden();
  expect(sessionAuthorizations[0]).toBe("Bearer stale-token");
  expect(await authTokenCookies(context)).toEqual([]);

  await page.reload();
  await expect(page.locator("#auth-overlay")).toHaveClass(/visible/);
  await expect(page.locator("#auth-error")).toHaveText("");
  expect(sessionAuthorizations[sessionAuthorizations.length - 1]).toBeUndefined();
});

test("registers the versioned service worker, precaches the built shell and serves offline", async ({
  page,
  context,
}) => {
  await page.addInitScript(() => {
    window.__swRegisterCalls = [];
    const proto = ServiceWorkerContainer.prototype;
    const original = proto.register;
    proto.register = function register(url, options) {
      window.__swRegisterCalls.push([url, options]);
      return original.call(this, url, options);
    };
  });
  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") return respondJson(route, []);
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect
    .poll(() => page.evaluate(() => window.__swRegisterCalls.length))
    .toBeGreaterThanOrEqual(1);
  expect(await page.evaluate(() => window.__swRegisterCalls)).toEqual([
    ["/sw.js", { scope: "/", updateViaCache: "none" }],
  ]);
  await page.evaluate(async () => {
    await navigator.serviceWorker.ready;
    for (let i = 0; i < 100 && !navigator.serviceWorker.controller; i += 1) {
      await new Promise((resolve) => setTimeout(resolve, 20));
    }
  });
  expect(await page.evaluate(() => navigator.serviceWorker.controller !== null)).toBe(true);

  const cacheState = await page.evaluate(async () => {
    const keys = await caches.keys();
    const cache = await caches.open("hrdr-hub-shell-v3");
    const requests = await cache.keys();
    return {
      keys,
      urls: requests.map((request) => new URL(request.url).pathname).sort(),
    };
  });
  const expectedPaths = builtShellPaths();
  expect(expectedPaths.some((entry) => entry.startsWith("/assets/"))).toBe(true);
  expect(cacheState.keys).toContain("hrdr-hub-shell-v3");
  expect(cacheState.keys).not.toContain("hrdr-hub-shell-v2");
  expect(cacheState.urls).toEqual([...expectedPaths].sort());
  expect(cacheState.urls).not.toContain("/sw.js");
  expect(cacheState.urls.some((entry) => entry.startsWith("/api/"))).toBe(false);

  await page.unroute("**/api/**");
  await context.setOffline(true);
  const offlineResults = await page.evaluate(async () => {
    const manifest = await fetch("/manifest.webmanifest");
    const cssPath = performance
      .getEntriesByType("resource")
      .map((entry) => new URL(entry.name).pathname)
      .find((entry) => entry.startsWith("/assets/") && entry.endsWith(".css"));
    const css = await fetch(cssPath);
    let apiResult;
    try {
      await fetch("/api/auth");
      apiResult = "ok";
    } catch {
      apiResult = "failed";
    }
    return {
      manifestOk: manifest.ok,
      manifestBody: await manifest.text(),
      cssOk: css.ok,
      cssBody: await css.text(),
      apiResult,
    };
  });
  expect(offlineResults.manifestOk).toBe(true);
  expect(offlineResults.manifestBody).toContain("hrdr hub");
  expect(offlineResults.cssOk).toBe(true);
  expect(offlineResults.cssBody).toContain(".sidebar");
  expect(offlineResults.apiResult).toBe("failed");

  // A session deep link reloads the shell from the cache while offline.
  await page.goto("/hs_a");
  await expect(page.locator(".app")).toBeVisible();
  await expect(page).toHaveTitle(/hrdr hub/);
  await expect.poll(() => new URL(page.url()).pathname).toBe("/hs_a");
  await context.setOffline(false);
});

test("keeps the entry under the reader still while rows above are measured", async ({
  page,
  context,
}) => {
  const pageErrors = [];
  page.on("pageerror", (err) => pageErrors.push(String(err)));
  page.on("console", (msg) => {
    if (msg.type() === "error") pageErrors.push(msg.text());
  });
  // Bearer mode needs a stored token before the session stream runs.
  await setAuthTokenCookie(context, "good-token");

  let streamCalls = 0;
  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") return respondJson(route, [makeSession()]);
    if (pathname === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      if (streamCalls === 1) {
        return route.fulfill({
          status: 200,
          headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
          // Served from a file: 600 frames inline here would make this
          // spec unreadable.
          body: fs.readFileSync(
            path.resolve(path.dirname(fileURLToPath(import.meta.url)), "scroll-stream-body.txt"),
            "utf8",
          ),
        });
      }
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: "",
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect(page.getByText("short 599")).toBeVisible();

  // Sample every frame: the first visible entry's offset below the viewport
  // top together with the scroll position.
  await page.evaluate(() => {
    window.__samples = [];
    window.__sampleRaf = null;
    const el = document.querySelector("#transcript");
    const sample = () => {
      const elTop = el.getBoundingClientRect().top;
      let first = null;
      for (const row of el.querySelectorAll(".transcript-item")) {
        const rect = row.getBoundingClientRect();
        if (rect.bottom > elTop + 1) {
          first = row;
          break;
        }
      }
      window.__samples.push({
        scrollTop: el.scrollTop,
        top: first ? first.getBoundingClientRect().top - elTop : null,
        text: first ? first.textContent.slice(0, 24) : null,
      });
      window.__sampleRaf = requestAnimationFrame(sample);
    };
    window.__sampleRaf = requestAnimationFrame(sample);
  });

  // One real wheel gesture, over the transcript itself so its wheel handler
  // runs. Before it, work out where the gesture will land: the top spacer
  // carries every row above the window as one sum, the mounted rows carry
  // their measured heights, and the landing has to sit just inside the
  // mounted region — readable here, while the rows the gesture pushes into
  // the window above it are still estimated.
  const anchorResult = await page.evaluate(() => {
    const el = document.querySelector("#transcript");
    const spacerTop =
      Number.parseFloat(document.querySelector(".transcript-spacer-top").style.height) || 0;
    const target = spacerTop + 50;
    const delta = target - el.scrollTop;
    let cumulative = spacerTop;
    for (const row of el.querySelectorAll(".transcript-item")) {
      const height = row.getBoundingClientRect().height;
      if (cumulative + height > target) {
        return { delta, anchor: { id: row.dataset.itemId, top: cumulative - target } };
      }
      cumulative += height;
    }
    return { delta, anchor: null };
  });
  const anchor = anchorResult.anchor;
  expect(anchor).not.toBeNull();

  const box = await page.locator("#transcript").boundingBox();
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.wheel(0, anchorResult.delta);
  // Everything sampled after this marker is measuring only: the wheel's own
  // scroll is behind it, so every later pair is compared — a correction
  // applied twice moves the row even though the scroll position changed.
  await page.evaluate(() => {
    window.__samples.push({ marker: true });
  });
  await page.waitForTimeout(750);
  await page.evaluate(() => cancelAnimationFrame(window.__sampleRaf));

  // While only measuring happens, the entry under the reader must not move:
  // a measurement above it that is not compensated shifts it.
  const jumps = await page.evaluate(() => {
    const marker = window.__samples.findIndex((s) => s.marker);
    const samples = window.__samples.slice(marker + 1).filter((s) => s.top !== null);
    const bad = [];
    for (let i = 1; i < samples.length; i += 1) {
      const prev = samples[i - 1];
      const cur = samples[i];
      if (Math.abs(cur.top - prev.top) > 4) {
        bad.push({ prev, cur });
      }
    }
    return bad;
  });
  expect(jumps).toEqual([]);

  // The corrections run in the same task as the wheel that triggered them,
  // between two samples, so the settled layout is what shows a correction
  // applied twice: the entry the wheel put under the reader must be the one
  // sitting there now, at the offset the pre-measurement layout gave it.
  const settled = await page.evaluate(() => {
    const el = document.querySelector("#transcript");
    const elTop = el.getBoundingClientRect().top;
    for (const row of el.querySelectorAll(".transcript-item")) {
      const rect = row.getBoundingClientRect();
      if (rect.bottom > elTop + 1) {
        return { id: row.dataset.itemId, top: rect.top - elTop };
      }
    }
    return null;
  });
  expect(settled).not.toBeNull();
  expect(settled.id).toBe(anchor.id);
  expect(Math.abs(settled.top - anchor.top)).toBeLessThan(4);
  expect(pageErrors).toEqual([]);
});

test("never moves a swipe's momentum with the page's own corrections", async ({
  page,
  context,
}) => {
  const pageErrors = [];
  page.on("pageerror", (err) => pageErrors.push(String(err)));
  // Bearer mode needs a stored token before the session stream runs.
  await setAuthTokenCookie(context, "good-token");

  let streamCalls = 0;
  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") return respondJson(route, [makeSession()]);
    if (pathname === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      if (streamCalls === 1) {
        return route.fulfill({
          status: 200,
          headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
          body: fs.readFileSync(
            path.resolve(path.dirname(fileURLToPath(import.meta.url)), "scroll-stream-body.txt"),
            "utf8",
          ),
        });
      }
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: "",
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect(page.getByText("short 599")).toBeVisible();

  // A swipe up from the tail, driven the way a phone reports one: the touch
  // events, then the scroll position, which is all the page sees of the
  // momentum a swipe leaves behind. Every scrollTop write is timed, so the
  // page's own corrections can be told apart from the swipe's movement.
  const writes = await page.evaluate(async () => {
    const el = document.querySelector("#transcript");
    const descriptor = Object.getOwnPropertyDescriptor(Element.prototype, "scrollTop");
    const writes = [];
    let driving = false;
    Object.defineProperty(el, "scrollTop", {
      configurable: true,
      get() {
        return descriptor.get.call(this);
      },
      set(value) {
        writes.push({ by: driving ? "swipe" : "page", at: performance.now() });
        descriptor.set.call(this, value);
      },
    });
    const drive = (value) => {
      driving = true;
      el.scrollTop = value;
      driving = false;
    };
    const frame = () => new Promise((resolve) => requestAnimationFrame(resolve));

    el.dispatchEvent(new Event("touchstart", { bubbles: true }));
    el.dispatchEvent(new Event("touchmove", { bubbles: true }));
    for (let step = 0; step < 12; step += 1) {
      drive(el.scrollTop - 120);
      await frame();
      await frame();
    }
    el.dispatchEvent(new Event("touchend", { bubbles: true }));
    for (let step = 0; step < 24; step += 1) {
      drive(el.scrollTop - 60);
      await frame();
      await frame();
    }
    // The momentum ends: let the quiet window pass and the correction it held
    // land.
    await new Promise((resolve) => setTimeout(resolve, 800));
    return writes;
  });

  // The page's correction waits for the momentum to settle: no write of its
  // own lands within the hold that follows a swipe's own movement.
  const HOLD_MS = 150;
  const duringMomentum = [];
  let lastSwipe = null;
  for (const write of writes) {
    if (write.by === "swipe") {
      lastSwipe = write.at;
      continue;
    }
    if (lastSwipe !== null && write.at - lastSwipe < HOLD_MS) {
      duringMomentum.push(Math.round(write.at - lastSwipe));
    }
  }
  expect(duringMomentum).toEqual([]);
  // The held correction did land once the swipe settled, so nothing above was
  // achieved by never correcting at all.
  expect(writes.some((write) => write.by === "page")).toBe(true);
  expect(pageErrors).toEqual([]);
});

test('"↓ New" appears while scrolled up, jumps to the bottom and goes away', async ({
  page,
  context,
}) => {
  const pageErrors = [];
  page.on("pageerror", (err) => pageErrors.push(String(err)));
  // Bearer mode needs a stored token before the session stream runs.
  await setAuthTokenCookie(context, "good-token");

  let streamCalls = 0;
  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") return respondJson(route, [makeSession()]);
    if (pathname === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      const headers = {
        "Content-Type": "text/event-stream",
        "Cache-Control": "no-cache",
      };
      if (streamCalls === 1) {
        return route.fulfill({
          status: 200,
          headers,
          // Served from a file: 600 frames inline here would make this spec
          // unreadable.
          body: fs.readFileSync(
            path.resolve(
              path.dirname(fileURLToPath(import.meta.url)),
              "scroll-stream-body.txt",
            ),
            "utf8",
          ),
        });
      }
      if (streamCalls === 2) {
        // The reconnect continues past the 600 frames already served; the
        // cursor only accepts a higher seq.
        return route.fulfill({
          status: 200,
          headers,
          body: [601, 602]
            .map((seq) => sseFrame(seq, "notice", { message: "late " + seq }))
            .join(""),
        });
      }
      return route.fulfill({ status: 200, headers, body: "" });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect(page.getByText("short 599")).toBeVisible();
  const button = page.locator(".new-messages-btn");
  await expect(button).toBeHidden();

  // One real wheel gesture over the transcript itself, to the top of it, so
  // its own handlers see the reader scroll up.
  const box = await page.locator("#transcript").boundingBox();
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.wheel(0, -1_000_000);
  await expect
    .poll(() =>
      page.evaluate(() => document.querySelector("#transcript").scrollTop),
    )
    .toBeLessThan(100);
  await expect(button).toBeHidden();

  // The first stream ends after its 600 frames; the reconnect delivers two
  // more while the reader is still scrolled up. The new rows sit at the
  // bottom, outside the mounted window, so the button is their first sign.
  await expect.poll(() => streamCalls).toBeGreaterThanOrEqual(2);
  await expect(button).toBeVisible({ timeout: 20_000 });
  const buttonBox = await button.boundingBox();
  expect(buttonBox.height).toBeGreaterThanOrEqual(44);
  expect(buttonBox.width).toBeGreaterThanOrEqual(44);

  // On a phone the button stands clear of the composer and its Send button.
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(button).toBeVisible();
  const narrow = await button.boundingBox();
  for (const selector of ["#composer-form", "#send-btn"]) {
    const other = await page.locator(selector).boundingBox();
    const overlaps =
      narrow.x < other.x + other.width &&
      other.x < narrow.x + narrow.width &&
      narrow.y < other.y + other.height &&
      other.y < narrow.y + narrow.height;
    expect(overlaps, "the button covers " + selector).toBe(false);
  }

  await button.click();
  await expect(button).toBeHidden();
  await expect(page.getByText("late 601")).toBeVisible();
  await expect
    .poll(() =>
      page.evaluate(() => {
        const el = document.querySelector("#transcript");
        return el.scrollHeight - el.scrollTop - el.clientHeight;
      }),
    )
    .toBeLessThan(4);
  expect(pageErrors).toEqual([]);
});

test("collapses tool calls, colours diffs and keeps question actions usable", async ({
  page,
  context,
}) => {
  await setAuthTokenCookie(context, "good-token");
  const replyBodies = [];
  const frames = [
    sseFrame(1, "tool_start", {
      id: "s1",
      name: "shell",
      args: JSON.stringify({ command: "echo hello" }),
    }),
    sseFrame(2, "tool_output", { id: "s1", chunk: "hello\n" }),
    sseFrame(3, "tool_end", { id: "s1", name: "shell", ok: true, result: "hello\n" }),
    sseFrame(4, "tool_start", {
      id: "e1",
      name: "edit",
      args: JSON.stringify({ path: "a.txt", old_string: "old", new_string: "new" }),
    }),
    sseFrame(5, "tool_end", {
      id: "e1",
      name: "edit",
      ok: true,
      result: "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+new\n",
    }),
    sseFrame(6, "ask_prompt", {
      request_id: "req1",
      question: "Pick one",
      options: ["A", "B"],
    }),
  ];
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const pathname = new URL(request.url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") {
      return respondJson(route, [makeSession({ run_state: "idle" })]);
    }
    if (pathname === "/api/sessions/hs_a/stream") {
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: frames.join(""),
      });
    }
    if (pathname === "/api/sessions/hs_a/ask/req1") {
      replyBodies.push(JSON.parse(request.postData() || "{}"));
      return respondJson(route, { ok: true });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  // The shell call is a section member: the section arrives collapsed, so the
  // reader lists it before its card is on the page.
  await expect(page.locator(".activity-summary")).toHaveCount(1);
  await page.locator(".activity-summary").click();
  await expect(page.locator(".tool-card")).toHaveCount(2);
  const cards = page.locator(".tool-card");
  await expect(cards.nth(0)).not.toHaveAttribute("open");
  await expect(cards.nth(0).locator(".tool-headline")).toHaveText("echo hello");
  await expect(cards.nth(0).locator(".tool-head")).toContainText("shell");
  await cards.nth(0).locator("summary").click();
  await expect(cards.nth(0)).toHaveAttribute("open");
  const outputPres = cards
    .nth(0)
    .locator(".tool-pre")
    .filter({ hasText: /^hello/ });
  await expect(outputPres).toHaveCount(1);
  await expect(outputPres).toHaveText(/^hello/);
  await expect(cards.nth(1).locator(".diff-add")).toHaveCSS(
    "color",
    "rgb(63, 185, 80)",
  );
  await expect(cards.nth(1).locator(".diff-remove")).toHaveCSS(
    "color",
    "rgb(248, 81, 73)",
  );

  const ask = page.locator(".interactive-card");
  const buttons = ask.locator(".interactive-actions .btn");
  await expect(buttons).toHaveCount(4);
  const boxes = await buttons.evaluateAll((els) =>
    els.map((el) => ({
      width: el.getBoundingClientRect().width,
      top: el.getBoundingClientRect().top,
    })),
  );
  expect(new Set(boxes.map((box) => Math.round(box.width))).size).toBe(1);
  for (let i = 1; i < boxes.length; i += 1) {
    expect(boxes[i].top).toBeGreaterThan(boxes[i - 1].top);
  }
  await expect(page.getByRole("button", { name: "Chat about it" })).not.toHaveClass(
    /btn-primary/,
  );
  await expect(page.locator("#cancel-btn")).toBeVisible();
  await page.getByRole("button", { name: "Dismiss" }).click();
  await expect(ask.locator(".interactive-status")).toHaveText("Dismissed");
  expect(replyBodies).toEqual([{ option: null, chat_about_it: false }]);
});

function twoSessions() {
  return [
    makeSession(),
    makeSession({
      hub_session_id: "hs_b",
      session_id: "sess-b",
      session_name: "beta",
      node_fingerprint: "sha256:" + "b".repeat(64),
      run_state: "running",
    }),
  ];
}

// Serves two sessions and an empty stream for each; `pageOrContext` is either,
// so a second tab gets the same routes when a context is passed.
async function routeTwoSessions(pageOrContext, streams, { token = null } = {}) {
  await pageOrContext.route("**/api/**", async (route) => {
    const request = route.request();
    const pathname = new URL(request.url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") {
      if (token && request.headers().authorization !== "Bearer " + token) {
        return respondJson(route, { error: "unauthorized" }, 401);
      }
      return respondJson(route, twoSessions());
    }
    if (pathname.endsWith("/stream")) {
      streams.push(pathname);
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: "",
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });
}

test("keeps the active session in the page URL across picks, reloads and deep links", async ({
  page,
  context,
}) => {
  const streams = [];
  await routeTwoSessions(context, streams);

  await page.goto("/");
  await expect(page.locator("#active-title")).toContainText("alpha · box");
  await expect.poll(() => page.url()).toBe(BASE_URL + "hs_a");
  const historyBeforePick = await page.evaluate(() => history.length);

  await page.locator('.session-item[data-session-id="hs_b"]').click();
  await expect(page.locator("#active-title")).toContainText("beta · box");
  await expect.poll(() => page.url()).toBe(BASE_URL + "hs_b");
  // replaceState wrote the URL: picking a session adds no history entry.
  expect(await page.evaluate(() => history.length)).toBe(historyBeforePick);

  const streamsBeforeReload = streams.length;
  await page.reload();
  await expect(page.locator("#active-title")).toContainText("beta · box");
  await expect(page.locator('.session-item[data-session-id="hs_b"]')).toHaveClass(
    /active/,
  );
  await expect.poll(() => page.url()).toBe(BASE_URL + "hs_b");
  // The reloaded page streams the session from the URL and nothing else.
  await expect
    .poll(() => streams.slice(streamsBeforeReload))
    .toContain("/api/sessions/hs_b/stream");
  expect(new Set(streams.slice(streamsBeforeReload))).toEqual(
    new Set(["/api/sessions/hs_b/stream"]),
  );

  const deep = await context.newPage();
  await deep.goto("/hs_b?keep=1#chat");
  await expect(deep.locator("#active-title")).toContainText("beta · box");
  await expect(deep.locator('.session-item[data-session-id="hs_b"]')).toHaveClass(
    /active/,
  );
  await expect
    .poll(() => deep.url())
    .toBe(BASE_URL + "hs_b?keep=1#chat");
  await deep.close();
});

test("falls back from an unknown session deep link and sign-out clears the URL session", async ({
  page,
  context,
}) => {
  const streams = [];
  await setAuthTokenCookie(context, "good-token");
  await routeTwoSessions(context, streams, { token: "good-token" });

  await page.goto("/hs_gone");
  await expect(page.locator("#active-title")).toContainText("alpha · box");
  await expect.poll(() => page.url()).toBe(BASE_URL + "hs_a");
  await expect.poll(() => streams).toContain("/api/sessions/hs_a/stream");

  await page.locator("#signout-btn").click();
  await expect(page.locator("#auth-overlay")).toHaveClass(/visible/);
  await expect.poll(() => page.url()).toBe(BASE_URL);
});

test("follows the browser back and forward buttons between session URLs", async ({
  page,
}) => {
  const streams = [];
  await routeTwoSessions(page, streams);

  await page.goto("/hs_a");
  await expect(page.locator("#active-title")).toContainText("alpha · box");

  await page.evaluate(() => history.pushState(null, "", "/hs_b"));
  await page.evaluate(() => dispatchEvent(new PopStateEvent("popstate")));
  await expect(page.locator("#active-title")).toContainText("beta · box");
  await expect.poll(() => page.url()).toBe(BASE_URL + "hs_b");

  await page.goBack();
  await expect(page.locator("#active-title")).toContainText("alpha · box");
  await expect.poll(() => page.url()).toBe(BASE_URL + "hs_a");
  await expect.poll(() => streams).toContain("/api/sessions/hs_a/stream");
});

test("shows the update banner when the hub build changes and reloads onto the new build", async ({
  page,
}) => {
  const pageErrors = [];
  page.on("pageerror", (err) => pageErrors.push(String(err)));
  const requested = [];
  page.on("request", (request) => {
    requested.push({
      path: new URL(request.url()).pathname,
      resourceType: request.resourceType(),
    });
  });

  let hubVersion = "0.39.0+aaaaaaa";
  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    const versionHeaders = { "X-Hrdr-Version": hubVersion };
    if (pathname === "/api/auth") {
      return respondJson(route, { mode: "bearer" }, 200, versionHeaders);
    }
    if (pathname === "/api/sessions") {
      return respondJson(route, [makeSession({ run_state: "idle" })], 200, versionHeaders);
    }
    if (pathname === "/api/sessions/hs_a/stream") {
      return route.fulfill({
        status: 200,
        headers: {
          "Content-Type": "text/event-stream",
          "Cache-Control": "no-cache",
          ...versionHeaders,
        },
        body: "",
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404, versionHeaders);
  });

  await page.goto("/");
  await expect(page.locator("#session-list .session-item").first()).toBeVisible();
  await expect(page.locator("#hub-update-banner")).toHaveCount(0);

  // The same build on a later response keeps the banner hidden.
  await page.locator("#refresh-btn").click();
  await expect(page.locator("#hub-update-banner")).toHaveCount(0);

  // A restarted hub reports a new build: the banner offers the reload.
  hubVersion = "0.40.0+bbbbbbb";
  await page.locator("#refresh-btn").click();
  await expect(page.locator("#hub-update-banner")).toBeVisible();
  await expect(page.locator("#hub-update-banner")).toContainText(
    "A new hrdr hub is available (0.39.0+aaaaaaa \u2192 0.40.0+bbbbbbb).",
  );
  await expect(page.getByRole("button", { name: "Reload" })).toBeVisible();

  // Reloading navigates to the hub again — the session path the URL holds —
  // and the new document fetches its own scripts from the hub instead of
  // keeping the old build's page, then treats the build it lands on as the
  // baseline.
  const beforeReload = requested.length;
  await Promise.all([page.waitForEvent("load"), page.locator("#hub-update-reload").click()]);
  await expect(page.locator("#session-list .session-item").first()).toBeVisible();
  await expect(page.locator("#hub-update-banner")).toHaveCount(0);
  expect(await page.evaluate(() => location.pathname)).toBe("/hs_a");
  const afterReload = requested.slice(beforeReload);
  expect(
    afterReload.some((entry) => entry.resourceType === "document" && entry.path === "/hs_a"),
  ).toBe(true);
  expect(
    afterReload.filter(
      (entry) => entry.resourceType === "script" && entry.path.startsWith("/assets/"),
    ).length,
  ).toBeGreaterThan(0);
  expect(pageErrors).toEqual([]);
});

test("draws a card per tool, with a todo list diff and bounded output", async ({
  page,
  context,
}) => {
  await setAuthTokenCookie(context, "good-token");
  const longOutput = Array.from({ length: 30 }, (_, i) => "row " + String(i)).join("\n");
  const frames = [
    sseFrame(1, "turn_start"),
    sseFrame(2, "tool_start", {
      id: "t1",
      name: "todo_update",
      args: JSON.stringify({
        updates: [{ id: 2, status: "cancelled" }],
      }),
    }),
    sseFrame(3, "tool_end", {
      id: "t1",
      name: "todo_update",
      ok: true,
      result:
        "Updated #2.\n#1 ✓ shipped\n    ↳ cargo test: 4 passed\n#2 ✗ dropped\n#3   still open\n",
    }),
    sseFrame(4, "tool_start", {
      id: "t2",
      name: "shell",
      args: JSON.stringify({ command: "seq 30" }),
    }),
    sseFrame(5, "tool_end", { id: "t2", name: "shell", ok: true, result: longOutput }),
    sseFrame(6, "tool_start", {
      id: "t3",
      name: "mcp__github__list_issues",
      args: JSON.stringify({ state: "open", per_page: 30 }),
    }),
    sseFrame(7, "tool_end", {
      id: "t3",
      name: "mcp__github__list_issues",
      ok: true,
      result: "three issues",
    }),
  ];
  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") {
      return respondJson(route, [makeSession({ run_state: "idle" })]);
    }
    if (pathname === "/api/sessions/hs_a/stream") {
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: frames.join(""),
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect(page.locator(".activity-summary")).toHaveCount(1);
  await page.locator(".activity-summary").click();
  const cards = page.locator(".tool-card");
  await expect(cards).toHaveCount(3);

  // The todo card draws the list diff: cancelled struck through, completed with
  // its evidence, the unchanged row plain.
  const todo = page.locator('.tool-card[data-tool="todo"]');
  await todo.locator("summary").click();
  await expect(todo).toHaveAttribute("open");
  await expect(todo.locator(".todo-removed .todo-content")).toHaveText("dropped");
  await expect(todo.locator(".todo-removed .todo-content")).toHaveCSS(
    "text-decoration-line",
    "line-through",
  );
  await expect(todo.locator(".todo-removed .todo-changes")).toHaveText(
    "status → cancelled",
  );
  await expect(todo.locator(".todo-evidence")).toContainText("cargo test: 4 passed");
  await expect(todo.locator(".todo-unchanged .todo-content")).toHaveText([
    "shipped",
    "still open",
  ]);

  // A long shell output is cut at the card's limit and opened by its reader.
  const shell = page.locator('.tool-card[data-tool="shell"]');
  await shell.locator("summary").click();
  await expect(shell.locator(".tool-pre")).not.toContainText("row 29");
  await shell.locator(".tool-more").click();
  await expect(shell.locator(".tool-pre")).toContainText("row 29");

  // An unknown tool shows key/value arg rows, never the raw JSON.
  const generic = page.locator('.tool-card[data-tool="generic"]');
  await generic.locator("summary").click();
  await expect(generic.locator(".generic-arg")).toHaveCount(2);
  await expect(generic).toContainText("per_page");
  await expect(generic).not.toContainText('{"state"');
  await expect(generic.locator(".tool-pre")).toHaveText("three issues");
});

test("the desktop composer uses the TUI Enter bindings", async ({ page }) => {
  const prompts = [];
  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") return respondJson(route, [makeSession()]);
    if (pathname === "/api/sessions/hs_a/stream") {
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: sseFrame(1, "text_delta", { text: "desktop ready" }),
      });
    }
    if (pathname === "/api/sessions/hs_a/prompt") {
      prompts.push(route.request().postDataJSON());
      return respondJson(route, { ok: true });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect(page.getByText("desktop ready")).toBeVisible();
  await expect(page.locator(".shortcut-hint")).toContainText("Enter to send");
  const input = page.locator("#prompt-input");
  await expect(input).toBeEnabled();

  // Shift+Enter and Alt+Enter insert newlines instead of sending.
  await input.fill("line one");
  await input.press("Shift+Enter");
  await input.type("line two");
  await expect(input).toHaveValue("line one\nline two");
  await input.press("Alt+Enter");
  await expect(input).toHaveValue("line one\nline two\n");
  expect(prompts).toEqual([]);

  // A trailing backslash before Enter is stripped and becomes a newline.
  await input.fill("keep this \\");
  await input.press("Enter");
  await expect(input).toHaveValue("keep this \n");
  await input.type("next");
  await expect(input).toHaveValue("keep this \nnext");
  expect(prompts).toEqual([]);

  // The Enter that confirms an IME composition is ignored.
  await input.fill("composing");
  await input.evaluate((el) => {
    el.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: "Enter",
        isComposing: true,
        bubbles: true,
        cancelable: true,
      }),
    );
  });
  await expect(input).toHaveValue("composing");
  expect(prompts).toEqual([]);

  // Ctrl+Enter sends the draft.
  await input.fill("ctrl enter");
  await input.press("Control+Enter");
  await expect.poll(() => prompts.length).toBe(1);
  expect(prompts).toEqual([{ text: "ctrl enter" }]);
  await expect(input).toHaveValue("");

  // Plain Enter sends too.
  await input.fill("plain enter");
  await input.press("Enter");
  await expect.poll(() => prompts.length).toBe(2);
  expect(prompts).toEqual([{ text: "ctrl enter" }, { text: "plain enter" }]);
  await expect(input).toHaveValue("");
});

test("nests a sub-agent under its parent and views its transcript alone", async ({
  page,
}) => {
  const parent = makeSession({ run_state: "idle" });
  const child = makeSession({
    hub_session_id: "hc_child",
    session_id: "child-a",
    child_label: "sub-agent: edit",
    parent_hub_session_id: "hs_a",
    run_state: "finished",
  });
  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    // The hub sorts by last-seen, so the sub-agent can stand first.
    if (pathname === "/api/sessions") return respondJson(route, [child, parent]);
    if (pathname === "/api/sessions/hs_a/stream") {
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: sseFrame(1, "text_delta", { text: "main reply" }),
      });
    }
    if (pathname === "/api/sessions/hc_child/stream") {
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: sseFrame(1, "text_delta", { text: "child reply" }),
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  // A page with nothing selected opens the parent, not the running sub-agent.
  await expect(page.getByText("main reply")).toBeVisible();
  const rows = page.locator("#session-list .session-item");
  await expect(rows).toHaveCount(2);
  await expect(rows.nth(0)).toHaveAttribute("data-session-id", "hs_a");
  await expect(rows.nth(1)).toHaveClass(/session-child/);
  await expect(rows.nth(1).locator(".session-name")).toHaveText("sub-agent: edit");
  await expect(rows.nth(1).locator(".session-state-pill")).toHaveText("finished");

  const tabs = page.locator("#subagent-bar .subagent-tab");
  await expect(tabs.nth(0)).toHaveText("Main");
  await expect(tabs.nth(1)).toContainText("sub-agent: edit");
  await expect(tabs.nth(0)).toHaveAttribute("aria-selected", "true");

  await tabs.nth(1).click();
  await expect(page.getByText("child reply")).toBeVisible();
  await expect(page.getByText("main reply")).toHaveCount(0);
  await expect(tabs.nth(1)).toHaveAttribute("aria-selected", "true");
  await expect(page.locator("#active-title")).toContainText(
    "sub-agent: edit · sub-agent",
  );
  // The hub refuses every command route for a child, so the page offers none.
  await expect(page.locator("#prompt-input")).toBeDisabled();
  await expect(page.getByRole("button", { name: "Send" })).toBeDisabled();
  await expect(page.locator("#prompt-input")).toHaveAttribute(
    "placeholder",
    "Sub-agent transcripts are view only.",
  );
  await expect(page.locator("#cancel-btn")).toBeHidden();

  await tabs.nth(0).click();
  await expect(page.getByText("main reply")).toBeVisible();
  await expect(page.locator("#prompt-input")).toBeEnabled();
});

test("shows the open ask queue, counts it and answers a question behind the front", async ({
  page,
  context,
}) => {
  await setAuthTokenCookie(context, "good-token");
  const answerPaths = [];
  const frames = [
    sseFrame(1, "ask_queue", {
      asks: [
        { request_id: "req1", question: "First?", options: ["A", "B"] },
        { request_id: "req2", question: "Second?", options: ["C", "D"] },
      ],
    }),
    sseFrame(2, "ask_prompt", {
      request_id: "req1",
      question: "First?",
      options: ["A", "B"],
    }),
  ];
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const pathname = new URL(request.url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") {
      return respondJson(route, [makeSession({ run_state: "running" })]);
    }
    if (pathname === "/api/sessions/hs_a/stream") {
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: frames.join(""),
      });
    }
    if (pathname.startsWith("/api/sessions/hs_a/ask/")) {
      answerPaths.push(pathname);
      return respondJson(route, { ok: true });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  const queue = page.locator("#ask-queue");
  await expect(queue).toHaveCount(1);
  await expect(queue.locator(".ask-queue-head")).toHaveText("Question · 2 open");
  const entries = queue.locator(".ask-queue-entry");
  await expect(entries).toHaveCount(2);
  await expect(entries.nth(0)).toContainText("First?");
  await expect(entries.nth(1)).toContainText("Second?");

  // The front question's card carries its own buttons, and the question waiting
  // behind it is answerable from the queue: its reply names its own request id.
  await expect(page.locator(".interactive-card .interactive-actions .btn")).toHaveCount(4);
  await entries.nth(1).locator(".ask-queue-actions .btn").first().click();
  await expect.poll(() => answerPaths).toEqual(["/api/sessions/hs_a/ask/req2"]);
});
