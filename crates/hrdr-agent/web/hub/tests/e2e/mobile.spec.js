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

// PNG width and height from IHDR, or null when the bytes are not a PNG.
function pngSize(bytes) {
  const signature = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
  if (bytes.length < 24 || signature.some((byte, index) => bytes[index] !== byte)) {
    return null;
  }
  const view = Buffer.from(bytes);
  if (view.subarray(12, 16).toString("ascii") !== "IHDR") {
    return null;
  }
  return { width: view.readUInt32BE(16), height: view.readUInt32BE(20) };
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

test("safe-area insets keep the topbar, transcript and composer clear of a notch", async ({
  page,
  context,
}) => {
  const INSET_PX = 20;
  const version = { current: "0.39.0+aaaaaaa" };
  await setAuthCookie(context, "good-token");
  await mockSignedInHub(page, { version });
  await page.setViewportSize(PHONE_VIEWPORTS[0]);
  await page.goto("/");
  await expect(page.getByText("phone ready")).toBeVisible();

  // The document asks for the full screen under the notch, and headless
  // Chromium reports every safe-area inset as 0, so the checks below compare
  // the base padding with the padding the same styles produce once the inset
  // custom properties are non-zero.
  await expect(page.locator('head meta[name="viewport"]')).toHaveAttribute(
    "content",
    /viewport-fit=cover/,
  );
  await expect(
    page.locator('head meta[name="apple-mobile-web-app-status-bar-style"]'),
  ).toHaveAttribute("content", "black-translucent");

  const paddings = () =>
    page.evaluate(() => {
      const read = (selector) => {
        const style = getComputedStyle(document.querySelector(selector));
        return {
          top: parseFloat(style.paddingTop),
          right: parseFloat(style.paddingRight),
          bottom: parseFloat(style.paddingBottom),
          left: parseFloat(style.paddingLeft),
        };
      };
      return {
        topbar: read(".topbar"),
        transcript: read(".transcript"),
        composer: read(".composer-wrap"),
        sidebarHeader: read(".sidebar-header"),
        sessionList: read(".session-list"),
        authOverlay: read(".auth-overlay"),
      };
    });
  const base = await paddings();
  expect(base).toEqual({
    topbar: { top: 10, right: 14, bottom: 10, left: 14 },
    transcript: { top: 0, right: 16, bottom: 0, left: 16 },
    composer: { top: 10, right: 14, bottom: 10, left: 14 },
    sidebarHeader: { top: 12, right: 14, bottom: 12, left: 14 },
    sessionList: { top: 10, right: 8, bottom: 10, left: 8 },
    authOverlay: { top: 16, right: 16, bottom: 16, left: 16 },
  });

  await page.evaluate((inset) => {
    const style = document.documentElement.style;
    for (const name of ["--safe-top", "--safe-right", "--safe-bottom", "--safe-left"]) {
      style.setProperty(name, inset + "px");
    }
  }, INSET_PX);
  expect(await paddings()).toEqual({
    topbar: {
      top: base.topbar.top + INSET_PX,
      right: base.topbar.right + INSET_PX,
      bottom: base.topbar.bottom,
      left: base.topbar.left + INSET_PX,
    },
    transcript: {
      top: base.transcript.top,
      right: base.transcript.right + INSET_PX,
      bottom: base.transcript.bottom,
      left: base.transcript.left + INSET_PX,
    },
    composer: {
      top: base.composer.top,
      right: base.composer.right + INSET_PX,
      bottom: base.composer.bottom + INSET_PX,
      left: base.composer.left + INSET_PX,
    },
    sidebarHeader: {
      top: base.sidebarHeader.top,
      right: base.sidebarHeader.right,
      bottom: base.sidebarHeader.bottom,
      left: base.sidebarHeader.left + INSET_PX,
    },
    sessionList: {
      top: base.sessionList.top,
      right: base.sessionList.right,
      bottom: base.sessionList.bottom + INSET_PX,
      left: base.sessionList.left + INSET_PX,
    },
    authOverlay: {
      top: base.authOverlay.top + INSET_PX,
      right: base.authOverlay.right + INSET_PX,
      bottom: base.authOverlay.bottom + INSET_PX,
      left: base.authOverlay.left + INSET_PX,
    },
  });

  // The drawer's measured top follows the inset-padded topbar.
  const drawerAgainstTopbar = () =>
    page.evaluate(() => {
      const topbar = document.querySelector(".topbar").getBoundingClientRect();
      const drawer = document.querySelector("#sidebar").getBoundingClientRect();
      const drawerTop = parseFloat(
        getComputedStyle(document.documentElement).getPropertyValue("--drawer-top"),
      );
      return {
        drawerVariableBelowTopbar: Math.abs(drawerTop - topbar.bottom),
        drawerGap: drawer.top - topbar.bottom,
      };
    });
  await page.locator("#menu-btn").click();
  await expect(page.locator("#sidebar")).toHaveClass(/open/);
  await expect
    .poll(async () => Math.round((await drawerAgainstTopbar()).drawerGap * 10) / 10)
    .toBe(0);
  expect((await drawerAgainstTopbar()).drawerVariableBelowTopbar).toBeLessThanOrEqual(
    BOX_TOLERANCE_PX,
  );

  // With the update banner above it, the banner carries the top inset and the
  // topbar keeps its base padding.
  version.current = "0.40.0+bbbbbbb";
  await page.locator("#refresh-btn").click();
  await expect(page.locator("#hub-update-banner")).toBeVisible();
  const bannerPaddings = await page.evaluate(() => {
    const banner = getComputedStyle(document.querySelector("#hub-update-banner"));
    const topbar = getComputedStyle(document.querySelector(".topbar"));
    return {
      banner: {
        top: parseFloat(banner.paddingTop),
        right: parseFloat(banner.paddingRight),
        bottom: parseFloat(banner.paddingBottom),
        left: parseFloat(banner.paddingLeft),
      },
      topbarTop: parseFloat(topbar.paddingTop),
    };
  });
  expect(bannerPaddings).toEqual({
    banner: {
      top: 9 + INSET_PX,
      right: 14 + INSET_PX,
      bottom: 9,
      left: 14 + INSET_PX,
    },
    topbarTop: base.topbar.top,
  });
  await expect
    .poll(async () => Math.round((await drawerAgainstTopbar()).drawerGap * 10) / 10)
    .toBe(0);

  // Above the phone breakpoint the sidebar is a column from the screen top, so
  // its header carries the top inset there; in the phone drawer it does not.
  await page.setViewportSize(DESKTOP_VIEWPORT);
  expect(await paddings().then(({ sidebarHeader }) => sidebarHeader)).toEqual({
    top: base.sidebarHeader.top + INSET_PX,
    right: base.sidebarHeader.right,
    bottom: base.sidebarHeader.bottom,
    left: base.sidebarHeader.left + INSET_PX,
  });
});

test("the app follows the visual viewport when the keyboard shrinks it", async ({
  page,
  context,
}) => {
  // Headless Chromium cannot open a soft keyboard, so the test stubs the
  // VisualViewport getters the app reads and fires the events it listens for.
  await page.addInitScript(() => {
    // Until the test sets a height, follow the real viewport: at document start
    // a mobile-emulated page still has the 980px fallback layout viewport.
    window.__visualViewport = { height: null, offsetTop: 0 };
    const proto = window.VisualViewport && window.VisualViewport.prototype;
    if (proto) {
      Object.defineProperty(proto, "height", {
        configurable: true,
        get: () => window.__visualViewport.height ?? window.innerHeight,
      });
      Object.defineProperty(proto, "offsetTop", {
        configurable: true,
        get: () => window.__visualViewport.offsetTop,
      });
    }
  });
  await setAuthCookie(context, "good-token");
  await mockSignedInHub(page);
  await page.setViewportSize(PHONE_VIEWPORTS[0]);
  await page.goto("/");
  await expect(page.getByText("phone ready")).toBeVisible();

  await expect(page.locator('head meta[name="viewport"]')).toHaveAttribute(
    "content",
    /interactive-widget=resizes-content/,
  );

  const view = () =>
    page.evaluate(() => {
      const root = getComputedStyle(document.documentElement);
      const app = document.querySelector(".app").getBoundingClientRect();
      const composer = document.querySelector(".composer-wrap").getBoundingClientRect();
      const topbar = document.querySelector(".topbar").getBoundingClientRect();
      return {
        vvh: root.getPropertyValue("--vvh").trim(),
        vvTop: root.getPropertyValue("--vv-top").trim(),
        appTop: app.top,
        appHeight: app.height,
        composerBottom: composer.bottom,
        drawerTop: parseFloat(root.getPropertyValue("--drawer-top")),
        topbarBottom: topbar.bottom,
      };
    });
  const setVisualViewport = (height, offsetTop, event) =>
    page.evaluate(
      ({ height, offsetTop, event }) => {
        window.__visualViewport.height = height;
        window.__visualViewport.offsetTop = offsetTop;
        window.visualViewport.dispatchEvent(new Event(event));
      },
      { height, offsetTop, event },
    );

  // Before any keyboard, `--vvh` is the viewport height the app fills.
  const before = await view();
  expect(before.vvh).toBe(PHONE_VIEWPORTS[0].height + "px");
  expect(before.appHeight).toBeCloseTo(PHONE_VIEWPORTS[0].height, 1);
  expect(before.composerBottom).toBeCloseTo(PHONE_VIEWPORTS[0].height, 1);

  // The keyboard shrinks the visible area to 500px: the app and its composer
  // follow it, and the drawer top still matches the topbar inside the app.
  await setVisualViewport(500, 0, "resize");
  await expect.poll(async () => (await view()).vvh).toBe("500px");
  const shrunk = await view();
  expect(shrunk.vvTop).toBe("0px");
  expect(shrunk.appTop).toBeCloseTo(0, 1);
  expect(shrunk.appHeight).toBeCloseTo(500, 1);
  expect(shrunk.composerBottom).toBeLessThanOrEqual(500 + BOX_TOLERANCE_PX);
  expect(Math.abs(shrunk.drawerTop - shrunk.topbarBottom)).toBeLessThanOrEqual(
    BOX_TOLERANCE_PX,
  );

  // A pan of the visual viewport moves the app with it.
  await setVisualViewport(500, 40, "scroll");
  await expect.poll(async () => (await view()).vvTop).toBe("40px");
  const panned = await view();
  expect(panned.appTop).toBeCloseTo(40, 1);
  expect(panned.appHeight).toBeCloseTo(500, 1);
  expect(panned.composerBottom).toBeLessThanOrEqual(540 + BOX_TOLERANCE_PX);
  expect(Math.abs(panned.drawerTop - panned.topbarBottom)).toBeLessThanOrEqual(
    BOX_TOLERANCE_PX,
  );
});

test("the manifest, head and icons carry the install metadata", async ({
  page,
  context,
  request,
}) => {
  await setAuthCookie(context, "good-token");
  await mockSignedInHub(page);
  await page.goto("/");
  await expect(page.getByText("phone ready")).toBeVisible();

  const manifestResponse = await request.get(BASE_URL + "manifest.webmanifest");
  expect(manifestResponse.status()).toBe(200);
  const manifest = await manifestResponse.json();
  expect(manifest.id).toBe("/");
  expect(manifest.orientation).toBe("any");
  expect(manifest.start_url).toBe("/");
  expect(manifest.scope).toBe("/");
  expect(manifest.display).toBe("standalone");
  // No shortcuts: the app serves `/` and `/<hub_session_id>` only, and nothing
  // in it creates a session, so there is no action a shortcut could open.
  expect(manifest.shortcuts ?? []).toEqual([]);
  expect(
    manifest.icons.map(({ src, sizes, type, purpose }) => ({ src, sizes, type, purpose })),
  ).toEqual([
    { src: "/icon-192.png", sizes: "192x192", type: "image/png", purpose: "any maskable" },
    { src: "/icon-512.png", sizes: "512x512", type: "image/png", purpose: "any maskable" },
  ]);

  for (const icon of manifest.icons) {
    const [iconWidth, iconHeight] = icon.sizes.split("x").map(Number);
    const response = await request.get(BASE_URL + icon.src.replace(/^\//, ""));
    expect(response.status(), icon.src).toBe(200);
    expect(pngSize(await response.body()), icon.src).toEqual({
      width: iconWidth,
      height: iconHeight,
    });
    // Maskable icons are cropped to a circle of radius 40% of the width: the
    // ring just outside that circle must be the opaque full-bleed background,
    // so nothing important - and no transparency - is cut off.
    const bleed = await page.evaluate(async (src) => {
      const img = new Image();
      img.src = src;
      await img.decode();
      const canvas = document.createElement("canvas");
      canvas.width = img.naturalWidth;
      canvas.height = img.naturalHeight;
      const ctx = canvas.getContext("2d");
      ctx.drawImage(img, 0, 0);
      const { data, width, height } = ctx.getImageData(0, 0, canvas.width, canvas.height);
      const pixel = (x, y) => {
        const offset = (y * width + x) * 4;
        return [data[offset], data[offset + 1], data[offset + 2], data[offset + 3]];
      };
      const ring = [];
      for (let step = 0; step < 48; step += 1) {
        const angle = (step / 48) * Math.PI * 2;
        ring.push(
          pixel(
            Math.round(width / 2 + Math.cos(angle) * width * 0.405),
            Math.round(height / 2 + Math.sin(angle) * height * 0.405),
          ),
        );
      }
      return { corner: pixel(0, 0), ring };
    }, icon.src);
    expect(bleed.corner[3], icon.src + " corner is opaque").toBe(255);
    expect(bleed.ring, icon.src + " background ring").toEqual(
      bleed.ring.map(() => bleed.corner),
    );
  }

  const appleTouch = page.locator('link[rel="apple-touch-icon"]');
  await expect(appleTouch).toHaveAttribute("sizes", "180x180");
  await expect(appleTouch).toHaveAttribute("href", "/icon-180.png");
  const touchResponse = await request.get(BASE_URL + "icon-180.png");
  expect(touchResponse.status()).toBe(200);
  expect(pngSize(await touchResponse.body())).toEqual({ width: 180, height: 180 });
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
  // The shell call is a section member: the reader lists its collapsed section.
  await expect(page.locator(".activity-summary")).toHaveCount(1);
  await page.locator(".activity-summary").click();
  await expect(page.getByText("Pick")).toBeVisible();
  await expect(page.locator(".usage-status")).toBeVisible();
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
    ".usage-status",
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

test("a tool card stays touch-sized and readable on a phone", async ({
  page,
  context,
}) => {
  await setAuthCookie(context, "good-token");
  const evidence = "cargo test -p hrdr-agent: 42 passed";
  await mockSignedInHub(page, {
    frames: [
      sseFrame(1, "turn_start"),
      sseFrame(2, "tool_start", {
        id: "t1",
        name: "todo_update",
        args: JSON.stringify({ updates: [{ id: 2, status: "completed" }] }),
      }),
      sseFrame(3, "tool_end", {
        id: "t1",
        name: "todo_update",
        ok: true,
        result:
          "Updated #2.\n#1 ✗ dropped\n#2 ✓ shipped\n    ↳ " + evidence + "\n",
      }),
      sseFrame(4, "tool_start", { id: "t2", name: "shell", args: JSON.stringify({ command: "seq 30" }) }),
      sseFrame(5, "tool_end", {
        id: "t2",
        name: "shell",
        ok: true,
        result: Array.from({ length: 30 }, (_, i) => "row " + String(i)).join("\n"),
      }),
    ],
  });
  await page.setViewportSize(PHONE_VIEWPORTS[0]);
  await page.goto("/");
  // Both calls are section members: the reader lists the collapsed section.
  await expect(page.locator(".activity-summary")).toHaveCount(1);
  await page.locator(".activity-summary").click();
  await expect(page.locator(".tool-card")).toHaveCount(2);

  for (const viewport of PHONE_VIEWPORTS) {
    await page.setViewportSize(viewport);
    const widths = await page
      .locator(".tool-card")
      .evaluateAll((cards) =>
        cards.map((card) => {
          const box = card.getBoundingClientRect();
          const transcript = document
            .querySelector(".transcript")
            .getBoundingClientRect();
          return { width: box.width, right: box.right, limit: transcript.right };
        }),
      );
    expect(widths.length).toBe(2);
    for (const box of widths) {
      expect(box.right, `card fits ${viewport.width}px`).toBeLessThanOrEqual(
        box.limit + BOX_TOLERANCE_PX,
      );
      expect(box.width).toBeGreaterThan(200);
    }
    const headHeights = await page
      .locator(".tool-head")
      .evaluateAll((heads) => heads.map((head) => head.getBoundingClientRect().height));
    for (const height of headHeights) {
      expect(height, `header target at ${viewport.width}px`).toBeGreaterThanOrEqual(
        44 - BOX_TOLERANCE_PX,
      );
    }
  }

  // The card opens on a tap and its controls are touch-sized too.
  const shell = page.locator('.tool-card[data-tool="shell"]');
  await shell.locator(".tool-head").click();
  await expect(shell).toHaveAttribute("open");
  const more = shell.locator(".tool-more");
  expect((await more.boundingBox()).height).toBeGreaterThanOrEqual(
    44 - BOX_TOLERANCE_PX,
  );
  await more.click();
  await expect(shell.locator(".tool-pre")).toContainText("row 29");

  // The todo diff keeps its strike-through and its 12px secondary text.
  const todo = page.locator('.tool-card[data-tool="todo"]');
  await todo.locator(".tool-head").click();
  await expect(todo.locator(".todo-removed .todo-content")).toHaveCSS(
    "text-decoration-line",
    "line-through",
  );
  const floors = await page.evaluate(() => ({
    chip: parseFloat(getComputedStyle(document.querySelector(".tool-chip")).fontSize),
    note: parseFloat(getComputedStyle(document.querySelector(".todo-evidence")).fontSize),
    title: parseFloat(getComputedStyle(document.querySelector(".todo-title")).fontSize),
  }));
  expect(floors.chip).toBeGreaterThanOrEqual(12);
  expect(floors.note).toBeGreaterThanOrEqual(12);
  expect(floors.title).toBeGreaterThanOrEqual(12);

  // The desktop layout keeps the smaller secondary sizes the floor raises.
  await page.setViewportSize(DESKTOP_VIEWPORT);
  const desktop = await page.evaluate(
    () => getComputedStyle(document.querySelector(".todo-title")).fontSize,
  );
  expect(desktop).toBe("11px");
});

test("every control a thumb taps clears the 44px touch target floor", async ({
  page,
  context,
}) => {
  await setAuthCookie(context, "good-token");
  await mockSignedInHub(page, {
    sessions: [
      makeSession({ run_state: "waiting_ask" }),
      makeSession({
        hub_session_id: "hc_1",
        session_id: "sess-c",
        parent_hub_session_id: "hs_a",
        child_label: "scout",
      }),
    ],
    frames: [
      sseFrame(1, "turn_start"),
      sseFrame(2, "reasoning_delta", { text: "think it through" }),
      sseFrame(3, "tool_start", { id: "t1", name: "shell", args: "echo hi" }),
      sseFrame(4, "tool_end", {
        id: "t1",
        name: "shell",
        ok: true,
        result: Array.from({ length: 30 }, (_, i) => "row " + String(i)).join("\n"),
      }),
      sseFrame(5, "tool_start", {
        id: "t2",
        name: "grep",
        args: JSON.stringify({ pattern: "const" }),
      }),
      sseFrame(6, "tool_end", {
        id: "t2",
        name: "grep",
        ok: true,
        result: "src/a.js:3:const x = 1;\nsrc/a.js:9:const y = 2;",
      }),
      sseFrame(7, "usage", { prompt_tokens: 1, completion_tokens: 2 }),
      sseFrame(8, "ask_prompt", {
        request_id: "req1",
        question: "Pick",
        options: ["A"],
      }),
    ],
  });
  await page.setViewportSize(PHONE_VIEWPORTS[0]);
  await page.goto("/");
  await expect(page.locator(".activity-summary")).toHaveCount(1);
  await page.locator(".activity-summary").click();
  await expect(page.locator(".tool-card")).toHaveCount(2);
  // Every card open, so its body and controls have a rendered box.
  for (const head of await page.locator(".tool-head").all()) {
    await head.click();
  }
  await expect(page.locator(".match-file")).toBeVisible();
  await expect(page.locator(".interactive-card")).toBeVisible();

  const targets = async (selectors, where) => {
    for (const selector of selectors) {
      const heights = await page
        .locator(selector)
        .evaluateAll((els) => els.map((el) => el.getBoundingClientRect().height));
      expect(heights.length, `${selector} is rendered ${where}`).toBeGreaterThan(0);
      for (const height of heights) {
        expect(height, `${selector} target ${where}`).toBeGreaterThanOrEqual(
          44 - BOX_TOLERANCE_PX,
        );
      }
    }
  };

  // Every selector the phone stylesheet gives the 44px floor, each one that
  // the frames above render.
  const pageControls = [
    "#menu-btn",
    "#cancel-btn",
    "#send-btn",
    ".subagent-tab",
    ".activity-summary",
    ".reasoning-card summary",
    ".tool-head",
    ".tool-more",
    ".tool-copy",
    ".match-file",
    ".interactive-actions .btn",
  ];
  const drawerControls = ["#refresh-btn", "#drawer-close-btn", ".session-item"];
  for (const viewport of PHONE_VIEWPORTS) {
    await page.setViewportSize(viewport);
    await targets(pageControls, `at ${viewport.width}px`);
  }

  await page.setViewportSize(PHONE_VIEWPORTS[0]);
  await page.locator("#menu-btn").click();
  await expect(page.locator("#sidebar")).toHaveClass(/open/);
  await targets(drawerControls, "in the phone drawer");
  await page.locator("#drawer-close-btn").click();
  await expect(page.locator("#sidebar")).not.toHaveClass(/open/);

  // The desktop layout keeps the smaller controls the phone floor raises.
  await page.setViewportSize(DESKTOP_VIEWPORT);
  const desktop = await page.evaluate(() => ({
    send: document.querySelector("#send-btn").getBoundingClientRect().height,
    summary: document.querySelector(".activity-summary").getBoundingClientRect().height,
  }));
  expect(desktop.send).toBeLessThan(44);
  expect(desktop.summary).toBeLessThan(44);
});

test("the dim secondary text clears the AA contrast floor on its own surface", async ({
  page,
  context,
}) => {
  const prompts = [];
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const pathname = new URL(request.url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") return respondJson(route, [makeSession()]);
    if (pathname === "/api/sessions/hs_a/stream") {
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: [
          sseFrame(1, "turn_start"),
          sseFrame(2, "tool_start", { id: "t1", name: "shell", args: "echo hi" }),
          sseFrame(3, "tool_end", { id: "t1", name: "shell", ok: true, result: "hi" }),
          sseFrame(4, "usage", { prompt_tokens: 1, completion_tokens: 2 }),
        ].join(""),
      });
    }
    if (pathname === "/api/sessions/hs_a/prompt") {
      prompts.push(request.postDataJSON());
      return respondJson(route, { ok: true });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await setAuthCookie(context, "good-token");
  await page.setViewportSize(PHONE_VIEWPORTS[0]);
  await page.goto("/");
  // A command prompt carries the dim note under the user's own bubble, which
  // sits on the tinted user surface rather than the plain page background.
  await page.locator("#prompt-input").fill("/new");
  await page.getByRole("button", { name: "Send" }).click();
  await expect(page.locator(".command-note")).toBeVisible();
  expect(prompts).toEqual([{ text: "/new" }]);
  await page.locator(".activity-summary").click();
  await expect(page.locator(".tool-card")).toHaveCount(1);
  await page.locator(".tool-head").click();
  await expect(page.locator(".tool-label").first()).toBeVisible();
  await expect(page.locator(".usage-status")).toBeVisible();

  const selectors = [
    ".session-cwd",
    ".turn-divider",
    ".activity-summary",
    ".tool-label",
    ".command-note",
    ".usage-status",
  ];
  // Each element's text colour against the surface behind it: the element's
  // own and its ancestors' background colours, blended from the root down.
  const ratios = await page.evaluate((list) => {
    const parse = (value) => {
      const match = /rgba?\(([^)]+)\)/.exec(value || "");
      if (!match) return null;
      const parts = match[1].split(/[\s,/]+/).filter(Boolean).map(Number);
      if (parts.length < 3 || parts.some((part) => Number.isNaN(part))) {
        return null;
      }
      return {
        r: parts[0],
        g: parts[1],
        b: parts[2],
        a: parts.length > 3 ? parts[3] : 1,
      };
    };
    const blend = (top, under) => ({
      r: top.r * top.a + under.r * (1 - top.a),
      g: top.g * top.a + under.g * (1 - top.a),
      b: top.b * top.a + under.b * (1 - top.a),
      a: 1,
    });
    const channel = (value) => {
      const c = value / 255;
      return c <= 0.04045 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
    };
    const luminance = (colour) =>
      0.2126 * channel(colour.r) +
      0.7152 * channel(colour.g) +
      0.0722 * channel(colour.b);
    const ratio = (fg, bg) => {
      const values = [luminance(fg), luminance(bg)].sort((a, b) => b - a);
      return (values[0] + 0.05) / (values[1] + 0.05);
    };
    const surface = (el) => {
      const layers = [];
      for (let node = el; node; node = node.parentElement) {
        const colour = parse(getComputedStyle(node).backgroundColor);
        if (colour && colour.a > 0) layers.push(colour);
      }
      let base = { r: 255, g: 255, b: 255, a: 1 };
      for (const layer of layers.reverse()) base = blend(layer, base);
      return base;
    };
    const report = {};
    for (const selector of list) {
      const el = document.querySelector(selector);
      if (!el) {
        report[selector] = null;
        continue;
      }
      const backdrop = surface(el);
      const text = parse(getComputedStyle(el).color);
      report[selector] =
        Math.round(ratio(blend(text, backdrop), backdrop) * 100) / 100;
    }
    return report;
  }, selectors);

  for (const selector of selectors) {
    expect(ratios[selector], `${selector} is rendered`).not.toBeNull();
    expect(ratios[selector], `${selector} contrast ratio`).toBeGreaterThanOrEqual(4.5);
  }
});

test("the touch keyboard's Enter inserts a newline instead of sending", async ({
  page,
  hasTouch,
}) => {
  test.skip(!hasTouch, "touch keyboard only");
  const prompts = [];
  await page.route("**/api/**", async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") return respondJson(route, [makeSession()]);
    if (pathname === "/api/sessions/hs_a/stream") {
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: sseFrame(1, "text_delta", { text: "touch ready" }),
      });
    }
    if (pathname === "/api/sessions/hs_a/prompt") {
      prompts.push(route.request().postDataJSON());
      return respondJson(route, { ok: true });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect(page.getByText("touch ready")).toBeVisible();
  expect(
    await page.evaluate(
      () => matchMedia("(hover: hover) and (pointer: fine)").matches,
    ),
  ).toBe(false);

  const input = page.locator("#prompt-input");
  await input.fill("touch draft");
  await input.press("Enter");
  await expect(input).toHaveValue("touch draft\n");
  expect(prompts).toEqual([]);

  // Ctrl+Enter still sends on a touch device.
  await input.press("Control+Enter");
  await expect.poll(() => prompts.length).toBe(1);
  expect(prompts).toEqual([{ text: "touch draft" }]);
});
