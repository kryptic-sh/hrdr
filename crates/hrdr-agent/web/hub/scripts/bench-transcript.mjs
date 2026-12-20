// Repeatable Markdown parser/cache microbenchmark for hub PWA rendering paths.
//
// Runs in Node with jsdom so marked + DOMPurify execute against real DOM APIs.
// Reports deterministic parse/cache/window counters plus wall-clock timings
// from the same run. It does not mount Svelte components or a browser DOM tree.

import { performance } from "node:perf_hooks";
import { JSDOM } from "jsdom";
import {
  MAX_RETAINED_ITEMS,
  WINDOW_ESTIMATE_HEIGHT,
  WINDOW_FALLBACK_VIEWPORT,
  WINDOW_OVERSCAN,
  computeWindow,
} from "../src/lib/window.js";

const TOTAL_ENTRIES = 2000;
const TEXT_DELTAS = 600;
const REASONING_DELTAS = 400;
const TOOL_DELTAS = 300;
const DELTA_INTERVAL_MS = 4;
const REMOUNT_ENTRIES = 21;
const REMOUNT_PAINT_COUNT = 11;

const SAMPLE_MARKDOWN = [
  "## Review summary",
  "",
  "The **agent** checked _three_ files and `helpers`:",
  "",
  "- open [docs](https://example.com/docs)",
  "- run `cargo test`",
  "- confirm **bold** and ~~removed~~ text",
  "",
  "> quoted context line",
  "",
  "```rust",
  'fn main() { println!("hi"); }',
  "```",
  "",
  "| Item | Status |",
  "| --- | --- |",
  "| unit | ok |",
  "| e2e | ok |",
].join("\n");

const STREAM_MARKDOWN_PIECES = [
  "The ",
  "**agent** ",
  "checked ",
  "`helpers` ",
  "and ",
  "_notes_ ",
  "\n\n",
  "- item\n",
];

function setupDom() {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "http://127.0.0.1/",
  });
  globalThis.window = dom.window;
  globalThis.document = dom.window.document;
}

async function loadMarkdown() {
  setupDom();
  return import("../src/lib/markdown.js");
}

function pieceAt(index) {
  return STREAM_MARKDOWN_PIECES[index % STREAM_MARKDOWN_PIECES.length];
}

function naiveStreamingScenario(markdown) {
  const started = performance.now();
  let text = "";
  let reasoning = "";
  let toolOutput = "";
  for (let index = 0; index < TEXT_DELTAS; index += 1) {
    text += pieceAt(index);
    markdown.renderMarkdown(text);
  }
  for (let index = 0; index < REASONING_DELTAS; index += 1) {
    reasoning += pieceAt(index + 2);
    markdown.renderMarkdown(reasoning);
  }
  for (let index = 0; index < TOOL_DELTAS; index += 1) {
    toolOutput += `line ${index}\n`;
  }
  const elapsedMs = performance.now() - started;
  return {
    elapsedMs,
    stats: markdown.markdownStats(),
  };
}

function optimizedStreamingScenario(markdown) {
  const started = performance.now();
  const interval = markdown.STREAM_MARKDOWN_INTERVAL_MS;
  let elapsedVirtual = 0;

  const streamEntry = (entryKey, deltaCount, offset) => {
    let text = "";
    let timerExpiresAt = null;
    let firedParses = 0;
    for (let index = 0; index < deltaCount; index += 1) {
      const arrival = elapsedVirtual + index * DELTA_INTERVAL_MS;
      if (timerExpiresAt !== null && timerExpiresAt <= arrival) {
        markdown.renderMarkdown(text);
        firedParses += 1;
        timerExpiresAt = null;
      }
      text += pieceAt(index + offset);
      if (timerExpiresAt === null) {
        timerExpiresAt = arrival + interval;
      }
    }
    // Stream end cancels any pending timer and parses the final text once
    // through the bounded cache.
    markdown.renderMarkdownCached(entryKey, text);
    elapsedVirtual += deltaCount * DELTA_INTERVAL_MS;
    return firedParses;
  };

  const textTimerParses = streamEntry("assistant-active", TEXT_DELTAS, 0);
  const reasoningTimerParses = streamEntry("reasoning-active", REASONING_DELTAS, 2);
  let toolOutput = "";
  for (let index = 0; index < TOOL_DELTAS; index += 1) {
    toolOutput += `line ${index}\n`;
  }
  const elapsedMs = performance.now() - started;
  return {
    elapsedMs,
    timerParses: textTimerParses + reasoningTimerParses,
    stats: markdown.markdownStats(),
  };
}

function closedEntryScenario(markdown, cached) {
  const started = performance.now();
  const texts = [];
  for (let index = 0; index < REMOUNT_ENTRIES; index += 1) {
    texts.push(`${SAMPLE_MARKDOWN}\n\nEntry ${index}`);
  }
  for (let paint = 0; paint < REMOUNT_PAINT_COUNT; paint += 1) {
    for (let index = 0; index < REMOUNT_ENTRIES; index += 1) {
      const key = `closed-entry-${index}`;
      if (cached) {
        markdown.renderMarkdownCached(key, texts[index]);
      } else {
        markdown.renderMarkdown(texts[index]);
      }
    }
  }
  const elapsedMs = performance.now() - started;
  return { elapsedMs, stats: markdown.markdownStats() };
}

function windowMountedBounds() {
  let maxMounted = 0;
  let topMounted = 0;
  const totalHeight = TOTAL_ENTRIES * WINDOW_ESTIMATE_HEIGHT;
  for (let scrollTop = 0; scrollTop <= totalHeight; scrollTop += WINDOW_ESTIMATE_HEIGHT) {
    const window = computeWindow(TOTAL_ENTRIES, scrollTop, WINDOW_FALLBACK_VIEWPORT);
    const mounted = window.end - window.start;
    maxMounted = Math.max(maxMounted, mounted);
    if (scrollTop === 0) {
      topMounted = mounted;
    }
  }
  return { maxMounted, topMounted };
}

function fmt(value) {
  return Number(value).toFixed(2);
}

async function main() {
  const markdown = await loadMarkdown();
  const { maxMounted, topMounted } = windowMountedBounds();

  markdown.resetMarkdownState();
  const naive = naiveStreamingScenario(markdown);
  const naiveCounts = { ...naive.stats };

  markdown.resetMarkdownState();
  const optimized = optimizedStreamingScenario(markdown);
  const optimizedCounts = { ...optimized.stats };

  markdown.resetMarkdownState();
  const naiveClosed = closedEntryScenario(markdown, false);
  const naiveClosedCounts = { ...naiveClosed.stats };

  markdown.resetMarkdownState();
  const cachedClosed = closedEntryScenario(markdown, true);
  const cachedClosedCounts = { ...cachedClosed.stats };

  const totalDeltas = TEXT_DELTAS + REASONING_DELTAS + TOOL_DELTAS;
  console.log("hrdr hub PWA Markdown parser/cache microbenchmark (no DOM mount)");
  console.log(
    `transcript entries: total=${TOTAL_ENTRIES} mounted_top=${topMounted} mounted_max=${maxMounted} viewport=${WINDOW_FALLBACK_VIEWPORT}px estimate=${WINDOW_ESTIMATE_HEIGHT}px overscan=${WINDOW_OVERSCAN} retention_cap=${MAX_RETAINED_ITEMS}`,
  );
  console.log(
    `streaming deltas: total=${totalDeltas} text=${TEXT_DELTAS} reasoning=${REASONING_DELTAS} tool_output=${TOOL_DELTAS} (plain append, no markdown parse) interval=${DELTA_INTERVAL_MS}ms debounce=${markdown.STREAM_MARKDOWN_INTERVAL_MS}ms`,
  );
  console.log(
    `naive parse-per-delta: parses=${naiveCounts.parses} elapsed_ms=${fmt(naive.elapsedMs)}`,
  );
  console.log(
    `optimized debounced+cached streaming: parses=${optimizedCounts.parses} cache_misses=${optimizedCounts.cacheMisses} cache_hits=${optimizedCounts.cacheHits} timer_parses=${optimized.timerParses} elapsed_ms=${fmt(optimized.elapsedMs)}`,
  );
  console.log(
    `closed-entry parser-cache lookups (entries=${REMOUNT_ENTRIES} calls=${REMOUNT_PAINT_COUNT}, no component mount): naive parses=${naiveClosedCounts.parses} elapsed_ms=${fmt(naiveClosed.elapsedMs)}`,
  );
  console.log(
    `closed-entry parser-cache lookups (entries=${REMOUNT_ENTRIES} calls=${REMOUNT_PAINT_COUNT}, no component mount): cached parses=${cachedClosedCounts.parses} cache_hits=${cachedClosedCounts.cacheHits} elapsed_ms=${fmt(cachedClosed.elapsedMs)}`,
  );
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
