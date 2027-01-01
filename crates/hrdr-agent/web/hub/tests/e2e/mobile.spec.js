import { expect, test } from "@playwright/test";

const BASE_URL = "http://127.0.0.1:4173/";
const AUTH_COOKIE_NAME = "hrdr_hub_token";
const E1 = "0123456789abcdef0123456789abcdef";
const PHONE_VIEWPORTS = [
  { width: 390, height: 844 },
  { width: 360, height: 800 },
];
const DESKTOP_VIEWPORT = { width: 1024, height: 800 };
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

async function respondJson(route, data, status = 200, headers = {}) {
  await route.fulfill({
    status,
    contentType: "application/json",
    headers: { "Cache-Control": "no-store", ...headers },
    body: JSON.stringify(data),
  });
}

async function mockSignedInHub(page, { sessions, frames, version } = {}) {
  const sessionList = sessions || [makeSession()];
  const streamFrames = frames || [
    sseFrame(1, "text_delta", { text: "phone ready" }),
  ];
  const versionHeaders = () =>
    version ? { "X-Hrdr-Version": version.current } : {};
  let streamCalls = 0;
  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") {
      return respondJson(route, { mode: "bearer" }, 200, versionHeaders());
    }
    if (pathname === "/api/sessions") {
      return respondJson(route, sessionList, 200, versionHeaders());
    }
    if (pathname === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      return route.fulfill({
        status: 200,
        headers: {
          "Content-Type": "text/event-stream",
          "Cache-Control": "no-cache",
          ...versionHeaders(),
        },
        body: streamCalls === 1 ? streamFrames.join("") : "",
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404, versionHeaders());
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

test("the Sessions button toggles the drawer and the drawer header closes it", async ({
  page,
  context,
}) => {
  const version = { current: "0.39.0+aaaaaaa" };
  await setAuthCookie(context, "good-token");
  await mockSignedInHub(page, { version });
  await page.goto("/");
  await expect(page.getByText("phone ready")).toBeVisible();

  const menuButton = page.locator("#menu-btn");
  const sidebar = page.locator("#sidebar");
  const closeButton = page.locator("#drawer-close-btn");
  const closeOnTop = () =>
    closeButton.evaluate((el) => {
      const box = el.getBoundingClientRect();
      const hit = document.elementFromPoint(
        box.left + box.width / 2,
        box.top + box.height / 2,
      );
      return hit !== null && (hit === el || el.contains(hit));
    });
  const drawerBelowTopbar = () =>
    page.evaluate(() => {
      const topbar = document.querySelector(".topbar").getBoundingClientRect();
      const drawer = document.querySelector("#sidebar").getBoundingClientRect();
      return drawer.top - topbar.bottom;
    });
  expect(await menuButton.getAttribute("aria-controls")).toBe(
    await sidebar.getAttribute("id"),
  );
  await expect(menuButton).toHaveAttribute("aria-expanded", "false");
  await expect(page.locator(".sidebar-header #drawer-close-btn")).toHaveCount(1);

  for (const viewport of PHONE_VIEWPORTS) {
    const where = `at ${viewport.width}px`;
    await page.setViewportSize(viewport);
    await expect(sidebar, where).not.toHaveClass(/open/);

    await menuButton.click();
    await expect(sidebar, where).toHaveClass(/open/);
    await expect(menuButton, where).toHaveAttribute("aria-expanded", "true");
    await expect(closeButton, where).toBeVisible();
    await expect(closeButton, where).toBeFocused();
    expect(
      await drawerBelowTopbar(),
      `drawer starts below the topbar ${where}`,
    ).toBeGreaterThanOrEqual(-BOX_TOLERANCE_PX);
    await expect.poll(closeOnTop).toBe(true);
    // The Sessions button sits above the open drawer, so it closes it too.
    expect(
      await menuButton.evaluate((el) => {
        const box = el.getBoundingClientRect();
        return el.contains(
          document.elementFromPoint(
            box.left + box.width / 2,
            box.top + box.height / 2,
          ),
        );
      }),
      `Sessions button is on top of the drawer ${where}`,
    ).toBe(true);
    await menuButton.click();
    await expect(sidebar, where).not.toHaveClass(/open/);
    await expect(menuButton, where).toHaveAttribute("aria-expanded", "false");
    await expect(menuButton, where).toBeFocused();

    await menuButton.click();
    await closeButton.click();
    await expect(sidebar, where).not.toHaveClass(/open/);
    await expect(menuButton, where).toBeFocused();

    await menuButton.click();
    await page.locator(".session-item").first().click();
    await expect(sidebar, where).not.toHaveClass(/open/);

    await menuButton.click();
    await page.keyboard.press("Escape");
    await expect(sidebar, where).not.toHaveClass(/open/);
    await expect(menuButton, where).toBeFocused();

    await menuButton.click();
    // The backdrop lies right of the drawer.
    await page.locator("#drawer-backdrop").click({
      position: { x: viewport.width - 10, y: 400 },
    });
    await expect(sidebar, where).not.toHaveClass(/open/);
  }

  // The update banner pushes the topbar down; the drawer follows it.
  await page.setViewportSize(PHONE_VIEWPORTS[0]);
  version.current = "0.40.0+bbbbbbb";
  await menuButton.click();
  await page.locator("#refresh-btn").click();
  await expect(page.locator("#hub-update-banner")).toBeVisible();
  await expect.poll(drawerBelowTopbar).toBeGreaterThanOrEqual(-BOX_TOLERANCE_PX);
  await expect.poll(closeOnTop).toBe(true);
  await closeButton.click();
  await expect(sidebar).not.toHaveClass(/open/);

  // Desktop keeps the sidebar on the page: no drawer controls.
  await page.setViewportSize(DESKTOP_VIEWPORT);
  await expect(menuButton).toBeHidden();
  await expect(closeButton).toBeHidden();
  await expect(sidebar).toBeVisible();
});

test("the transcript and session list contain their own over-scroll", async ({
  page,
  context,
}) => {
  await setAuthCookie(context, "good-token");
  await mockSignedInHub(page);
  await page.goto("/");
  await expect(page.getByText("phone ready")).toBeVisible();

  for (const viewport of PHONE_VIEWPORTS) {
    await page.setViewportSize(viewport);
    const overscroll = await page.evaluate(() => ({
      transcript: getComputedStyle(document.querySelector(".transcript")).overscrollBehavior,
      sessionList: getComputedStyle(document.querySelector(".session-list")).overscrollBehavior,
    }));
    expect(overscroll, `over-scroll at ${viewport.width}px`).toEqual({
      transcript: "contain",
      sessionList: "contain",
    });
  }
});

test("secondary text is at least 12px on a phone", async ({ page, context }) => {
  const FLOOR_PX = 12;
  await setAuthCookie(context, "good-token");
  await mockSignedInHub(page, {
    sessions: [makeSession({ run_state: "waiting_ask" })],
    frames: [
      sseFrame(1, "turn_start"),
      sseFrame(2, "tool_start", { id: "t1", name: "shell", args: "echo hi" }),
      sseFrame(3, "tool_end", { id: "t1", name: "shell", ok: false, result: "boom" }),
      sseFrame(4, "usage", { prompt_tokens: 1, completion_tokens: 2 }),
      sseFrame(5, "ask_prompt", { request_id: "req1", question: "Pick", options: ["A"] }),
    ],
  });
  await page.setViewportSize(PHONE_VIEWPORTS[0]);
  await page.goto("/");
  await expect(page.getByText("Pick")).toBeVisible();
  await expect(page.locator(".usage-pill")).toBeVisible();
  await expect(page.locator(".tool-error-tail")).toHaveText("boom");
  await expect(page.locator(".wait-badge")).toBeVisible();

  const selectors = [
    ".machine-header",
    ".machine-badge",
    ".session-state-pill",
    ".session-meta",
    ".session-cwd",
    ".wait-badge",
    ".active-sub",
    ".failed-turn",
    ".stream-badge",
    ".turn-divider",
    ".tool-badge",
    ".tool-label",
    ".tool-error-tail",
    ".usage-pill",
    ".interactive-title",
  ];
  for (const viewport of PHONE_VIEWPORTS) {
    await page.setViewportSize(viewport);
    for (const selector of selectors) {
      const fonts = await page
        .locator(selector)
        .evaluateAll((els) => els.map((el) => parseFloat(getComputedStyle(el).fontSize)));
      expect(fonts.length, `${selector} is rendered at ${viewport.width}px`).toBeGreaterThan(0);
      for (const size of fonts) {
        expect(size, `${selector} font-size at ${viewport.width}px`).toBeGreaterThanOrEqual(FLOOR_PX);
      }
    }
  }

  // Desktop keeps the sizes the phone floor does not touch.
  await page.setViewportSize(DESKTOP_VIEWPORT);
  const desktopFloors = await page.evaluate(() => ({
    machineHeader: getComputedStyle(document.querySelector(".machine-header")).fontSize,
    toolLabel: getComputedStyle(document.querySelector(".tool-label")).fontSize,
  }));
  expect(desktopFloors).toEqual({ machineHeader: "11px", toolLabel: "10px" });
});

test("the composer grows with its text up to the max height", async ({
  page,
  context,
}) => {
  const MAX_HEIGHT_PX = 180;
  const RESIZE_DRAFT = "word ".repeat(16).trim();
  const NARROW_VIEWPORT = { width: 300, height: 800 };
  await setAuthCookie(context, "good-token");
  await mockSignedInHub(page);
  await page.goto("/");
  await expect(page.getByText("phone ready")).toBeVisible();

  const input = page.locator("#prompt-input");
  const height = async () => (await input.boundingBox()).height;
  const interiorScroll = () =>
    input.evaluate((el) => el.scrollHeight - el.clientHeight);
  expect(await input.evaluate((el) => getComputedStyle(el).resize)).toBe("none");

  for (const viewport of PHONE_VIEWPORTS) {
    const where = `at ${viewport.width}px`;
    await page.setViewportSize(viewport);
    await input.fill("");
    const emptyHeight = await height();
    expect(emptyHeight, `empty composer ${where}`).toBeLessThan(MAX_HEIGHT_PX);

    await input.fill("one\ntwo\nthree\nfour");
    const grownHeight = await height();
    expect(grownHeight, `grown composer ${where}`).toBeGreaterThan(emptyHeight + 1);
    expect(grownHeight, `grown composer ${where}`).toBeLessThan(MAX_HEIGHT_PX - 1);

    await input.fill(
      Array.from({ length: 40 }, (_, i) => "line " + i).join("\n"),
    );
    expect(await height(), `capped composer ${where}`).toBeGreaterThan(MAX_HEIGHT_PX - 1);
    expect(await height(), `capped composer ${where}`).toBeLessThanOrEqual(
      MAX_HEIGHT_PX + BOX_TOLERANCE_PX,
    );

    await input.fill("");
    expect(await height(), `cleared composer ${where}`).toBeLessThanOrEqual(
      emptyHeight + BOX_TOLERANCE_PX,
    );
  }

  // A width change with no keystroke refits the draft that now wraps.
  await page.setViewportSize(PHONE_VIEWPORTS[0]);
  await input.fill(RESIZE_DRAFT);
  const wideHeight = await height();
  expect(await interiorScroll()).toBeLessThanOrEqual(1);
  await page.setViewportSize(NARROW_VIEWPORT);
  await expect.poll(height).toBeGreaterThan(wideHeight + 1);
  await expect.poll(interiorScroll).toBeLessThanOrEqual(1);
  const narrowHeight = await height();
  await page.setViewportSize(PHONE_VIEWPORTS[0]);
  await expect.poll(height).toBeLessThanOrEqual(narrowHeight - 1);
  await expect.poll(interiorScroll).toBeLessThanOrEqual(1);
});
