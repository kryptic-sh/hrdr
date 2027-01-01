import { expect, test } from "@playwright/test";

const BASE_URL = "http://127.0.0.1:4173/";
const AUTH_COOKIE_NAME = "hrdr_hub_token";
const E1 = "0123456789abcdef0123456789abcdef";
const PHONE_VIEWPORTS = [
  { width: 390, height: 844 },
  { width: 360, height: 800 },
];
// Subpixel layout rounding leaves a fraction of a CSS pixel to spare.
const BOX_TOLERANCE_PX = 0.5;

async function setAuthCookie(context, token) {
  await context.addCookies([
    { name: AUTH_COOKIE_NAME, value: token, url: BASE_URL, sameSite: "Strict" },
  ]);
}

function makeSession(overrides = {}) {
  return {
    hub_session_id: "hs_a",
    session_id: "sess-a",
    session_name: "alpha",
    machine: "box",
    node_fingerprint: "sha256:" + "a".repeat(64),
    connected: true,
    run_state: "idle",
    provider: "provider",
    model: "model",
    cwd: "/tmp",
    ...overrides,
  };
}

function sseFrame(seq, kind, fields = {}) {
  return (
    "data: " +
    JSON.stringify({
      seq,
      stream_epoch: E1,
      ts: 1,
      session_id: "sess-a",
      event: { kind, ...fields },
      truncated: false,
    }) +
    "\n\n"
  );
}

async function respondJson(route, data, status = 200) {
  await route.fulfill({
    status,
    contentType: "application/json",
    headers: { "Cache-Control": "no-store" },
    body: JSON.stringify(data),
  });
}

async function mockSignedInHub(page) {
  let streamCalls = 0;
  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") return respondJson(route, [makeSession()]);
    if (pathname === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: streamCalls === 1 ? sseFrame(1, "text_delta", { text: "phone ready" }) : "",
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });
}

async function composerFontSize(page) {
  return page.locator("#prompt-input").evaluate((el) => getComputedStyle(el).fontSize);
}

// `documentElement.scrollWidth` cannot see this: `.app` clips with
// `overflow: hidden`, so an over-wide box inside it leaves scrollWidth at the
// viewport width. Measure the rendered boxes instead. Every box is checked
// across the viewport's width; a box marked `vertical: true` is also checked
// against its height, which only the vertically centred auth card needs — the
// composer is bottom-anchored inside the clipped app.
async function boxesOutsideViewport(page, checks, viewport) {
  const offenders = [];
  for (const { selector, vertical = false } of checks) {
    const box = await page.locator(selector).boundingBox();
    if (!box || box.width <= 0 || box.height <= 0) {
      offenders.push(`${selector} has no rendered box`);
      continue;
    }
    if (box.x < -BOX_TOLERANCE_PX) {
      offenders.push(`${selector} starts left of the viewport: x=${box.x}`);
    }
    if (box.x + box.width > viewport.width + BOX_TOLERANCE_PX) {
      offenders.push(
        `${selector} runs past ${viewport.width}px: x=${box.x} width=${box.width}`,
      );
    }
    if (!vertical) continue;
    if (box.y < -BOX_TOLERANCE_PX) {
      offenders.push(`${selector} starts above the viewport: y=${box.y}`);
    }
    if (box.y + box.height > viewport.height + BOX_TOLERANCE_PX) {
      offenders.push(
        `${selector} runs past ${viewport.height}px: y=${box.y} height=${box.height}`,
      );
    }
  }
  return offenders;
}

test("a phone viewport keeps the composer at 16px and its boxes inside the width", async ({
  page,
  context,
}) => {
  await setAuthCookie(context, "good-token");
  await mockSignedInHub(page);
  await page.setViewportSize(PHONE_VIEWPORTS[0]);
  await page.goto("/");
  await expect(page.getByText("phone ready")).toBeVisible();

  for (const viewport of PHONE_VIEWPORTS) {
    await page.setViewportSize(viewport);
    await expect(page.locator("#prompt-input")).toBeVisible();
    expect(await composerFontSize(page), `composer font-size at ${viewport.width}px`).toBe("16px");
    expect(
      await boxesOutsideViewport(
        page,
        [{ selector: ".composer-wrap" }, { selector: "#prompt-input" }],
        viewport,
      ),
      `composer layout at ${viewport.width}px`,
    ).toEqual([]);
  }
});

test("the bearer-token input is 16px and its card fits the phone viewport", async ({ page }) => {
  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") return respondJson(route, { error: "unauthorized" }, 401);
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });
  await page.setViewportSize(PHONE_VIEWPORTS[0]);
  await page.goto("/");

  await expect(page.locator("#auth-overlay")).toHaveClass(/visible/);
  await expect(page.locator("#auth-token-input")).toBeVisible();
  const authInputs = page.locator(".auth-input");
  expect(await authInputs.count()).toBeGreaterThan(0);
  const fontSizes = await authInputs.evaluateAll((els) =>
    els.map((el) => getComputedStyle(el).fontSize),
  );
  expect(fontSizes).toEqual(fontSizes.map(() => "16px"));

  for (const viewport of PHONE_VIEWPORTS) {
    await page.setViewportSize(viewport);
    expect(
      await boxesOutsideViewport(
        page,
        [
          { selector: ".auth-overlay" },
          { selector: ".auth-card", vertical: true },
          { selector: "#auth-token-input" },
        ],
        viewport,
      ),
      `auth modal layout at ${viewport.width}px`,
    ).toEqual([]);
  }
});

test("the document declares the dark colour scheme", async ({ page, context }) => {
  await setAuthCookie(context, "good-token");
  await mockSignedInHub(page);
  await page.goto("/");
  await expect(page.getByText("phone ready")).toBeVisible();

  const colorScheme = await page.evaluate(
    () => getComputedStyle(document.documentElement).colorScheme,
  );
  expect(colorScheme).toContain("dark");
  await expect(page.locator('head meta[name="color-scheme"]')).toHaveAttribute(
    "content",
    "dark",
  );
});
