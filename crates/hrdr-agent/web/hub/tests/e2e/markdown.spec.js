import { expect, test } from "@playwright/test";

const E1 = "0123456789abcdef0123456789abcdef";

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

function collectErrors(page) {
  const errors = [];
  page.on("pageerror", (err) => errors.push(String(err)));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(msg.text());
  });
  return errors;
}

async function collectLayout(page) {
  return page.evaluate(() => {
    const transcript = document.querySelector("#transcript");
    const items = Array.from(document.querySelectorAll(".transcript-item"));
    const heights = items.map((item) => item.getBoundingClientRect().height);
    const topSpacer =
      Number.parseFloat(
        document.querySelector(".transcript-spacer-top").style.height,
      ) || 0;
    const bottomSpacer =
      Number.parseFloat(
        document.querySelector(".transcript-spacer-bottom").style.height,
      ) || 0;
    const sumRows = heights.reduce((sum, height) => sum + height, 0);
    const transcriptRect = transcript.getBoundingClientRect();
    const first = items[0]?.getBoundingClientRect();
    const last = items[items.length - 1]?.getBoundingClientRect();
    return {
      mounted: items.length,
      topSpacer,
      bottomSpacer,
      sumRows,
      scrollHeight: transcript.scrollHeight,
      clientHeight: transcript.clientHeight,
      clientWidth: transcript.clientWidth,
      scrollTop: transcript.scrollTop,
      firstTop: first ? first.top - transcriptRect.top + transcript.scrollTop : 0,
      lastBottom: last
        ? last.bottom - transcriptRect.top + transcript.scrollTop
        : 0,
      minHeight: heights.length ? Math.min(...heights) : 0,
      maxHeight: heights.length ? Math.max(...heights) : 0,
      firstId: items[0]?.dataset.itemId || "",
      lastId: items[items.length - 1]?.dataset.itemId || "",
    };
  });
}

async function scrollTranscriptIncrementally(page, targetMode) {
  await page.evaluate((mode) => {
    const transcript = document.querySelector("#transcript");
    const maxTop = Math.max(
      0,
      transcript.scrollHeight - transcript.clientHeight,
    );
    const start = transcript.scrollTop;
    const goal =
      mode === "bottom"
        ? maxTop
        : mode === "middle"
          ? Math.floor(maxTop / 2)
          : 0;
    const stepSize = 40;
    let current = start;
    while (Math.abs(goal - current) > 0.5) {
      const direction = goal < current ? -1 : 1;
      const next = current + direction * stepSize;
      const clamped =
        direction < 0 ? Math.max(goal, next) : Math.min(goal, next);
      transcript.dispatchEvent(
        new WheelEvent("wheel", {
          deltaY: direction * stepSize,
          bubbles: true,
        }),
      );
      transcript.scrollTop = clamped;
      transcript.dispatchEvent(new Event("scroll"));
      current = clamped;
    }
  }, targetMode);
}

function geometryConsistent(report) {
  return (
    report.mounted > 0 &&
    Math.abs(
      report.scrollHeight -
        (report.topSpacer + report.sumRows + report.bottomSpacer),
    ) <= 2 &&
    Math.abs(report.firstTop - report.topSpacer) <= 2 &&
    Math.abs(
      report.lastBottom - (report.topSpacer + report.sumRows),
    ) <= 2 &&
    report.topSpacer <= report.scrollTop + 2 &&
    report.topSpacer + report.sumRows >=
      report.scrollTop + report.clientHeight - 2
  );
}

function expectLayoutConsistent(report, total) {
  expect(report.mounted).toBeGreaterThan(0);
  expect(report.mounted).toBeLessThan(total);
  expect(
    Math.abs(
      report.scrollHeight -
        (report.topSpacer + report.sumRows + report.bottomSpacer),
    ),
  ).toBeLessThanOrEqual(2);
  expect(Math.abs(report.firstTop - report.topSpacer)).toBeLessThanOrEqual(2);
  expect(
    Math.abs(report.lastBottom - (report.topSpacer + report.sumRows)),
  ).toBeLessThanOrEqual(2);
  expect(report.topSpacer).toBeLessThanOrEqual(report.scrollTop + 2);
  expect(report.topSpacer + report.sumRows).toBeGreaterThanOrEqual(
    report.scrollTop + report.clientHeight - 2,
  );
}

test("renders sanitized markdown constructs and neutralizes XSS payloads", async ({ page }) => {
  const errors = collectErrors(page);
  await page.addInitScript(() => {
    window.__cspViolations = [];
    document.addEventListener("securitypolicyviolation", (event) => {
      window.__cspViolations.push(event.violatedDirective + " " + event.blockedURI);
    });
  });

  const markdown = [
    "# Heading",
    "",
    "**bold** _em_ ~~deleted~~ `inline code` [external](https://example.com/docs) [bad](javascript:window.__xss=1)",
    "",
    "- first",
    "- second",
    "",
    "1. one",
    "2. two",
    "",
    "```js",
    "const x = 1;",
    "```",
    "",
    "| Col A | Col B |",
    "| --- | ---: |",
    "| cell | 2 |",
    "",
    "> quoted passage",
    "",
    "<script>window.__xss = 'script'</script>",
    "<img src=x onerror=\"window.__xss='img'\">",
    "<iframe src=\"javascript:window.__xss='frame'\"></iframe>",
  ].join("\n");

  const frames = [
    sseFrame(1, "turn_start"),
    sseFrame(2, "reasoning_delta", { text: "**reasoning** ~~old~~" }),
    sseFrame(3, "text_delta", { text: markdown }),
    sseFrame(4, "tool_start", { id: "t1", name: "read", args: "**args**" }),
    sseFrame(5, "tool_output", { id: "t1", chunk: "**output** <b>raw</b>" }),
    sseFrame(6, "tool_end", {
      id: "t1",
      name: "read",
      ok: true,
      result: "# result",
    }),
    sseFrame(7, "notice", { message: "**notice markdown**" }),
    sseFrame(8, "turn_end", { error: "**boom**" }),
  ];
  let promptPosted = false;
  let streamCalls = 0;

  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const pathname = new URL(request.url()).pathname;
    if (pathname === "/api/auth") return respondJson(route, { mode: "bearer" });
    if (pathname === "/api/sessions") return respondJson(route, [makeSession()]);
    if (pathname === "/api/sessions/hs_a/stream") {
      streamCalls += 1;
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        body: streamCalls === 1 ? frames.join("") : "",
      });
    }
    if (pathname === "/api/sessions/hs_a/prompt") {
      promptPosted = true;
      return respondJson(route, { ok: true });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");

  const assistant = page.locator(".msg-assistant");
  await expect(assistant.locator("h1")).toHaveText("Heading");
  await expect(assistant.locator("strong")).toHaveText("bold");
  await expect(assistant.locator("em")).toHaveText("em");
  await expect(assistant.locator("del")).toHaveText("deleted");
  await expect(assistant.locator("p code")).toHaveText("inline code");
  await expect(assistant.locator("ul li")).toHaveCount(2);
  await expect(assistant.locator("ol li")).toHaveCount(2);
  await expect(assistant.locator("pre code")).toHaveClass("language-js");
  await expect(assistant.locator("pre code")).toContainText("const x = 1;");
  await expect(assistant.locator("table thead th")).toHaveCount(2);
  await expect(assistant.locator("table tbody td")).toHaveText(["cell", "2"]);
  await expect(assistant.locator("blockquote")).toContainText("quoted passage");

  const external = assistant.locator('a[href="https://example.com/docs"]');
  await expect(external).toHaveAttribute("target", "_blank");
  await expect(external).toHaveAttribute("rel", "noopener noreferrer");
  const hrefs = await assistant
    .locator("a")
    .evaluateAll((links) => links.map((link) => link.getAttribute("href")));
  expect(hrefs.every((href) => !/^(?:javascript|data|vbscript):/i.test(href || ""))).toBe(true);

  await expect(page.locator(".transcript script")).toHaveCount(0);
  await expect(page.locator(".transcript img")).toHaveCount(0);
  await expect(page.locator(".transcript iframe")).toHaveCount(0);
  expect(await page.evaluate(() => window.__xss)).toBeUndefined();

  await expect(page.locator(".reasoning-body strong")).toHaveText("reasoning");
  await expect(page.locator(".reasoning-body del")).toHaveText("old");
  await expect(page.locator(".notice-card strong").first()).toHaveText("notice markdown");
  await expect(page.locator(".error-card strong")).toHaveText("boom");

  const tool = page.locator(".tool-card");
  await expect(tool.locator(".tool-pre")).toHaveCount(3);
  await expect(tool.locator(".tool-pre").nth(0)).toHaveText("**args**");
  await expect(tool.locator(".tool-pre").nth(1)).toHaveText("**output** <b>raw</b>");
  await expect(tool.locator(".tool-pre").nth(2)).toHaveText("# result");
  await expect(tool.locator("strong")).toHaveCount(0);
  await expect(tool.locator("b")).toHaveCount(0);

  await page.locator("#prompt-input").fill("**user bold**");
  await page.locator("#send-btn").click();
  await expect(page.locator(".msg-user strong")).toHaveText("user bold");
  expect(promptPosted).toBe(true);

  expect(await page.evaluate(() => window.__cspViolations)).toEqual([]);
  expect(errors).toEqual([]);
});

test("expanded reasoning grows to its full height so only the transcript scrolls", async ({ page }) => {
  const errors = collectErrors(page);
  const lines = [];
  for (let index = 0; index < 80; index += 1) {
    lines.push(`reasoning line ${index}`);
  }
  const frames = [
    sseFrame(1, "turn_start"),
    sseFrame(2, "reasoning_delta", { text: lines.join("\n\n") }),
    sseFrame(3, "text_delta", { text: "answer" }),
  ];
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
        body: streamCalls === 1 ? frames.join("") : "",
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await page.locator(".reasoning-card summary").click();
  const body = page.locator(".reasoning-body");
  await expect(body).toContainText("reasoning line 79");
  const layout = await body.evaluate((node) => {
    const style = getComputedStyle(node);
    return {
      maxHeight: style.maxHeight,
      overflowY: style.overflowY,
      scrollHeight: node.scrollHeight,
      clientHeight: node.clientHeight,
    };
  });
  expect(layout.maxHeight).toBe("none");
  expect(layout.overflowY).toBe("visible");
  expect(layout.scrollHeight).toBeLessThanOrEqual(layout.clientHeight);
  // Taller than the transcript viewport: the transcript is what scrolls.
  const transcript = await page.locator("#transcript").evaluate((node) => ({
    scrollHeight: node.scrollHeight,
    clientHeight: node.clientHeight,
  }));
  expect(layout.clientHeight).toBeGreaterThan(transcript.clientHeight);
  expect(transcript.scrollHeight).toBeGreaterThan(transcript.clientHeight);
  expect(errors).toEqual([]);
});

test("windows long transcripts with CSP-safe spacer heights and scroll shifting", async ({ page }) => {
  const errors = collectErrors(page);
  await page.addInitScript(() => {
    window.__cspViolations = [];
    document.addEventListener("securitypolicyviolation", (event) => {
      window.__cspViolations.push(event.violatedDirective + " " + event.blockedURI);
    });
  });

  const total = 300;
  const frames = [];
  for (let index = 0; index < total; index += 1) {
    frames.push(sseFrame(index + 1, "notice", { message: `notice ${index}` }));
  }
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
        body: streamCalls === 1 ? frames.join("") : "",
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect
    .poll(() => page.locator(".transcript-item").count())
    .toBeGreaterThan(0);
  await expect
    .poll(async () => geometryConsistent(await collectLayout(page)))
    .toBe(true);
  const initial = await collectLayout(page);
  expectLayoutConsistent(initial, total);
  expect(initial.topSpacer).toBeGreaterThan(0);
  expect(initial.bottomSpacer).toBeGreaterThanOrEqual(0);
  expect(initial.scrollTop).toBeGreaterThan(0);

  await scrollTranscriptIncrementally(page, "middle");
  await expect
    .poll(async () => (await collectLayout(page)).firstId)
    .not.toBe(initial.firstId);
  await expect
    .poll(async () => geometryConsistent(await collectLayout(page)))
    .toBe(true);

  const middle = await collectLayout(page);
  expectLayoutConsistent(middle, total);
  expect(middle.firstId).not.toBe(initial.firstId);
  expect(middle.topSpacer).toBeGreaterThan(0);
  expect(middle.bottomSpacer).toBeGreaterThan(0);
  expect(middle.scrollTop).toBeGreaterThan(0);
  expect(middle.scrollTop).toBeLessThan(
    middle.scrollHeight - middle.clientHeight - 2,
  );

  expect(await page.evaluate(() => window.__cspViolations)).toEqual([]);
  expect(errors).toEqual([]);
});

test("keeps variable-height rows, measured spacers and sticky bottom consistent across scroll and resize", async ({
  page,
}) => {
  const errors = collectErrors(page);
  await page.addInitScript(() => {
    window.__cspViolations = [];
    document.addEventListener("securitypolicyviolation", (event) => {
      window.__cspViolations.push(event.violatedDirective + " " + event.blockedURI);
    });
  });

  const total = 60;
  const frames = [];
  for (let index = 0; index < total; index += 1) {
    let message;
    if (index % 2 === 0) {
      const lineCount = 3 + (index % 5) * 2;
      const lines = Array.from(
        { length: lineCount },
        (_, line) => `- **item ${index}.${line}** with enough text to wrap across lines`,
      ).join("\n");
      message = `## Section ${index}\n\n${lines}\n\n\`\`\`js\nconst value = ${index};\n\`\`\``;
    } else {
      message = `short **notice ${index}**`;
    }
    frames.push(sseFrame(index + 1, "notice", { message }));
  }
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
        body: streamCalls === 1 ? frames.join("") : "",
      });
    }
    return respondJson(route, { error: "unexpected " + pathname }, 404);
  });

  await page.goto("/");
  await expect
    .poll(async () => {
      const report = await collectLayout(page);
      return (
        geometryConsistent(report) &&
        report.scrollTop >= report.scrollHeight - report.clientHeight - 2
      );
    })
    .toBe(true);
  const initial = await collectLayout(page);
  expectLayoutConsistent(initial, total);
  expect(initial.maxHeight).toBeGreaterThan(initial.minHeight + 20);
  const initialWidth = initial.clientWidth;

  await scrollTranscriptIncrementally(page, "middle");
  await expect
    .poll(async () => (await collectLayout(page)).firstId)
    .not.toBe(initial.firstId);
  await expect
    .poll(async () => geometryConsistent(await collectLayout(page)))
    .toBe(true);
  const middle = await collectLayout(page);
  expectLayoutConsistent(middle, total);
  expect(middle.scrollTop).toBeGreaterThan(0);
  expect(middle.scrollTop).toBeLessThan(middle.scrollHeight - middle.clientHeight - 2);

  await scrollTranscriptIncrementally(page, "bottom");
  await expect
    .poll(async () => {
      const report = await collectLayout(page);
      return (
        geometryConsistent(report) &&
        report.scrollTop >= report.scrollHeight - report.clientHeight - 2
      );
    })
    .toBe(true);

  await page.setViewportSize({ width: 1000, height: 720 });
  await expect
    .poll(async () => {
      const report = await collectLayout(page);
      return (
        report.clientWidth < initialWidth - 20 &&
        geometryConsistent(report) &&
        report.scrollTop >= report.scrollHeight - report.clientHeight - 2
      );
    })
    .toBe(true);
  const resized = await collectLayout(page);
  expectLayoutConsistent(resized, total);
  expect(resized.clientWidth).toBeLessThan(initialWidth);

  expect(await page.evaluate(() => window.__cspViolations)).toEqual([]);
  expect(errors).toEqual([]);
});
