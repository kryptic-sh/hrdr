// Paint a captured hrdr terminal screen into a PNG.
//
// Usage: node scripts/render-tui-screenshot.mjs <screen.json> <out.png>
//
// The screen JSON is what the ignored `screenshots` tests in
// `crates/hrdr-tui/src/app/e2e/screenshots.rs` write: the real TUI's frame at a
// fixed terminal size, one entry per row of runs with the theme's own colours
// already resolved. This lays every character out in its own terminal cell at a
// fixed pixel width and screenshots the result with the hub's Playwright
// Chromium — the same browser the hub capture uses, which is why the import
// resolves through the hub's `node_modules`.

import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const HUB_DIR = path.join(REPO_ROOT, "crates", "hrdr-agent", "web", "hub");
const require = createRequire(path.join(HUB_DIR, "package.json"));
const { chromium } = require("@playwright/test");

/// The width every capture is rendered to, in CSS pixels: split across the
/// terminal's columns and rounded to a whole cell, so the image is `cell * cols`
/// wide — the same on every machine, whatever the host's monospace font
/// measures.
const TARGET_WIDTH = 1280;

/// Line height as a multiple of the font size: terminal rows sit closer
/// together than prose, without touching.
const LINE_HEIGHT_RATIO = 1.32;

/// The page colour for cells the frame painted no background on: hrdr paints
/// no page of its own, so the terminal's shows through, and Tokyo Night's is
/// the one the capture assumes when the theme names none.
const FALLBACK_PAGE = "#1a1b26";
const FALLBACK_FG = "#c0caf5";

/// A monospace stack for the terminal's glyphs: a Nerd Font first (box
/// drawing, block elements, braille and the arrow/bullet marks all present),
/// then the platforms' own mono fonts, then the generic fallback.
const MONO_STACK =
  '"JetBrainsMono Nerd Font Mono", "JetBrains Mono", "Hack Nerd Font Mono", ' +
  '"FiraCode Nerd Font Mono", "DejaVu Sans Mono", "Noto Sans Mono", Menlo, ' +
  'Consolas, "Liberation Mono", ui-monospace, monospace';

const [screenPath, outPath] = process.argv.slice(2);
if (!screenPath || !outPath) {
  console.error("usage: render-tui-screenshot.mjs <screen.json> <out.png>");
  process.exit(2);
}

const screen = JSON.parse(fs.readFileSync(screenPath, "utf8"));
const pageColor = screen.default_bg ?? FALLBACK_PAGE;
const defaultFg = screen.default_fg ?? FALLBACK_FG;

function escapeHtml(text) {
  return text
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function runStyle(span) {
  const style = [];
  if (span.fg) style.push(`color:${span.fg}`);
  if (span.bg) style.push(`background:${span.bg}`);
  if (span.bold) style.push("font-weight:700");
  if (span.dim) style.push("opacity:0.6");
  if (span.italic) style.push("font-style:italic");
  if (span.underline) style.push("text-decoration:underline");
  if (span.crossed_out) style.push("text-decoration:line-through");
  // Reverse video swaps the two, with the defaults standing in for whichever
  // side the cell painted none on.
  if (span.reversed) {
    style.push(`color:${span.bg ?? pageColor}`);
    style.push(`background:${span.fg ?? defaultFg}`);
  }
  return style.join(";");
}

// One grid cell per character: a terminal font's advance never decides where a
// glyph lands, its cell does — a check mark a hair wider than a cell, or an
// emoji two cells wide, spills into its neighbour rather than moving the rest
// of the row.
const rowsHtml = screen.lines
  .map((spans) => {
    const cells = [];
    for (const span of spans) {
      const style = runStyle(span);
      const attr = style ? ` style="${escapeHtml(style)}"` : "";
      for (const ch of Array.from(span.text)) {
        cells.push(`<i${attr}>${escapeHtml(ch)}</i>`);
      }
    }
    if (cells.length !== screen.cols) {
      throw new Error(
        `a captured row holds ${cells.length} cells, not ${screen.cols}: the capture ` +
          "wrote a cell whose symbol is not one character",
      );
    }
    return `<div class="row">${cells.join("")}</div>`;
  })
  .join("\n");

const html = `<!doctype html>
<html><head><meta charset="utf-8"><style>
  html, body { margin: 0; padding: 0; background: ${escapeHtml(pageColor)}; }
  #screen {
    display: block;
    font-family: ${MONO_STACK};
    color: ${escapeHtml(defaultFg)};
    background: ${escapeHtml(pageColor)};
  }
  .row { display: grid; white-space: pre; }
  .row i {
    display: block;
    font-style: normal;
    white-space: pre;
  }
</style></head>
<body><div id="screen">${rowsHtml}</div></body></html>`;

const browser = await chromium.launch({ args: ["--disable-partial-raster"] });
try {
  const context = await browser.newContext({ viewport: { width: TARGET_WIDTH, height: 200 } });
  const page = await context.newPage();
  await page.setContent(html, { waitUntil: "load" });
  // The font stack is only resolved once fonts are ready; measuring before that
  // would solve the cell against a fallback face.
  await page.evaluate(() => document.fonts.ready.then(() => true));

  const advancePerPx = await page.evaluate((stack) => {
    const probe = document.createElement("span");
    probe.textContent = "0000000000";
    probe.style.cssText = `position:absolute;visibility:hidden;white-space:pre;font:100px ${stack}`;
    document.body.appendChild(probe);
    const width = probe.getBoundingClientRect().width;
    probe.remove();
    return width / 10 / 100;
  }, MONO_STACK);

  // An integer cell width keeps every row's grid tracks exactly equal, and the
  // font size follows from it.
  const cell = Math.round(TARGET_WIDTH / screen.cols);
  const width = cell * screen.cols;
  const fontSize = cell / advancePerPx;
  const lineHeight = Math.round(fontSize * LINE_HEIGHT_RATIO);

  await page.evaluate(
    ({ cell, fontSize, lineHeight, width, cols }) => {
      const el = document.getElementById("screen");
      el.style.fontSize = `${fontSize}px`;
      el.style.lineHeight = `${lineHeight}px`;
      el.style.width = `${width}px`;
      for (const row of el.querySelectorAll(".row")) {
        row.style.gridTemplateColumns = `repeat(${cols}, ${cell}px)`;
        row.style.height = `${lineHeight}px`;
      }
      for (const cellEl of el.querySelectorAll(".row i")) {
        cellEl.style.height = `${lineHeight}px`;
      }
    },
    { cell, fontSize, lineHeight, width, cols: screen.cols },
  );

  // A glyph the resolved font stack does not cover draws the font's .notdef
  // box or nothing at all. Compare every glyph on the screen against one that
  // is certainly uncovered (a noncharacter): a match, or no ink, fails the
  // capture rather than shipping a box where a symbol belongs.
  const missing = await page.evaluate(() => {
    const family = getComputedStyle(document.getElementById("screen")).fontFamily;
    const text = Array.from(document.querySelectorAll(".row"))
      .map((row) => row.textContent)
      .join("");
    const canvas = document.createElement("canvas");
    canvas.width = 48;
    canvas.height = 48;
    const ctx = canvas.getContext("2d");
    const draw = (ch) => {
      ctx.clearRect(0, 0, canvas.width, canvas.height);
      ctx.font = `32px ${family}`;
      ctx.textBaseline = "middle";
      ctx.fillStyle = "#fff";
      ctx.fillText(ch, 2, 24);
      return canvas.toDataURL();
    };
    const notdef = draw("\u{10FFFF}");
    const blank = draw("");
    const bad = new Set();
    for (const ch of new Set(text)) {
      if (ch === " " || ch === "\n") continue;
      const bitmap = draw(ch);
      if (bitmap === notdef || bitmap === blank) bad.add(ch);
    }
    return [...bad];
  });
  if (missing.length > 0) {
    const list = missing
      .map(
        (ch) =>
          `${JSON.stringify(ch)} (U+${ch.codePointAt(0).toString(16).toUpperCase().padStart(4, "0")})`,
      )
      .join(", ");
    throw new Error(
      `the resolved monospace font does not draw these glyphs, so the capture would ` +
        `show boxes: ${list}\n` +
        `Install a monospace font that covers them (a Nerd Font, DejaVu Sans Mono or ` +
        `Noto Sans Mono) and re-run.`,
    );
  }

  const element = page.locator("#screen");
  await element.screenshot({ path: outPath, animations: "disabled" });
  console.log(
    `wrote ${path.relative(REPO_ROOT, outPath)} (${width}x${lineHeight * screen.rows} px, ` +
      `${screen.cols}x${screen.rows} cells of ${cell}px, font ${fontSize.toFixed(2)}px)`,
  );
} finally {
  await browser.close();
}
