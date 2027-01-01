import { beforeEach, describe, expect, it } from "vitest";
import {
  MARKDOWN_ALLOWED_ATTR,
  MARKDOWN_ALLOWED_TAGS,
  MARKDOWN_CACHE_LIMIT,
  STREAM_MARKDOWN_INTERVAL_MS,
  clearMarkdownCache,
  markdownStats,
  renderMarkdown,
  renderMarkdownCached,
  resetMarkdownState,
} from "../src/lib/markdown.js";

function asDom(html) {
  const root = document.createElement("div");
  root.innerHTML = html;
  return root;
}

describe("Markdown rendering and sanitization", () => {
  beforeEach(() => {
    resetMarkdownState();
  });

  it("renders GFM markdown constructs through marked", () => {
    const html = renderMarkdown(
      [
        "# Heading one",
        "",
        "## Heading two",
        "",
        "Text with **strong**, _em_, ~~struck~~ and `inline code`.",
        "",
        "- first item",
        "- second item",
        "",
        "1. one",
        "2. two",
        "",
        "> quoted passage",
        "",
        "[External](https://example.com/docs) and [internal](#section).",
        "",
        "```js",
        "const value = 1;",
        "```",
        "",
        "| Name | Value |",
        "| --- | ---: |",
        "| alpha | 1 |",
        "",
        "---",
      ].join("\n"),
    );
    const dom = asDom(html);
    expect(dom.querySelector("h1")).toHaveTextContent("Heading one");
    expect(dom.querySelector("h2")).toHaveTextContent("Heading two");
    expect(dom.querySelector("strong")).toHaveTextContent("strong");
    expect(dom.querySelector("em")).toHaveTextContent("em");
    expect(dom.querySelector("del")).toHaveTextContent("struck");
    expect(dom.querySelector("p > code")).toHaveTextContent("inline code");
    expect(Array.from(dom.querySelectorAll("ul > li")).map((li) => li.textContent)).toEqual([
      "first item",
      "second item",
    ]);
    expect(Array.from(dom.querySelectorAll("ol > li")).map((li) => li.textContent)).toEqual([
      "one",
      "two",
    ]);
    expect(dom.querySelector("blockquote")).toHaveTextContent("quoted passage");
    const external = dom.querySelector('a[href="https://example.com/docs"]');
    expect(external).not.toBeNull();
    expect(external).toHaveAttribute("target", "_blank");
    expect(external).toHaveAttribute("rel", "noopener noreferrer");
    const internal = dom.querySelector('a[href="#section"]');
    expect(internal).not.toBeNull();
    expect(internal).not.toHaveAttribute("target");
    expect(internal).not.toHaveAttribute("rel");
    const fenced = dom.querySelector("pre > code");
    expect(fenced).not.toBeNull();
    expect(fenced).toHaveClass("language-js");
    expect(fenced).toHaveTextContent("const value = 1;");
    expect(dom.querySelector("table thead th")).toHaveTextContent("Name");
    expect(dom.querySelector("table tbody td")).toHaveTextContent("alpha");
    expect(dom.querySelector("hr")).not.toBeNull();
  });

  it("strips scripts, event handlers, embedded frames and raw HTML while keeping text", () => {
    const html = renderMarkdown(
      [
        "<script>window.__xss = 1</script>",
        "",
        "<img src=x onerror=\"window.__xss = 2\">",
        "",
        "<iframe src=\"https://evil.example\"></iframe>",
        "",
        "<div onclick=\"window.__xss = 3\">raw div text</div>",
        "",
        "inline <span onmouseover=\"window.__xss = 4\">span text</span>",
        "",
        "**bold survives**",
      ].join("\n"),
    );
    const dom = asDom(html);
    expect(dom.querySelector("script")).toBeNull();
    expect(dom.querySelector("img")).toBeNull();
    expect(dom.querySelector("iframe")).toBeNull();
    expect(dom.querySelector("div")).toBeNull();
    // `span` is allowlisted for the shared highlighter's coloured runs, so a raw
    // one survives as an inert wrapper: no handler, no class, no attribute, and
    // its text is kept.
    const rawSpan = dom.querySelector("span");
    expect(rawSpan).not.toBeNull();
    expect(rawSpan.attributes).toHaveLength(0);
    expect(rawSpan).toHaveTextContent("span text");
    expect(html).not.toMatch(/on(error|click|mouseover|load)\s*=/i);
    expect(html).not.toContain("<script");
    expect(dom.textContent).toContain("raw div text");
    expect(dom.querySelector("strong")).toHaveTextContent("bold survives");
    expect(dom.querySelector("[onclick], [onerror], [onmouseover]")).toBeNull();
    expect(window.__xss).toBeUndefined();
  });

  it("rejects javascript: and data: links", () => {
    const html = renderMarkdown(
      [
        "[js](javascript:window.__xss=1)",
        "",
        "[data](data:text/html,<script>window.__xss=2</script>)",
        "",
        "[ok](https://example.com)",
      ].join("\n"),
    );
    const dom = asDom(html);
    const hrefs = Array.from(dom.querySelectorAll("a")).map((link) => link.getAttribute("href"));
    expect(hrefs).toContain("https://example.com");
    for (const href of hrefs) {
      expect(href || "").not.toMatch(/^\s*(?:javascript|data|vbscript):/i);
    }
    expect(html).not.toMatch(/javascript:/i);
    expect(html).not.toContain("data:text/html");
    expect(dom.textContent).toContain("js");
    expect(dom.textContent).toContain("data");
  });

  it("sanitizes link titles and attributes against attribute injection", () => {
    const html = renderMarkdown(
      '[x](https://example.com "title\\" onclick=\\"alert(1)")',
    );
    const dom = asDom(html);
    const link = dom.querySelector("a");
    expect(link).not.toBeNull();
    expect(link).not.toHaveAttribute("onclick");
    expect(link).toHaveAttribute("target", "_blank");
    expect(link).toHaveAttribute("rel", "noopener noreferrer");
  });

  it("keeps the bounded cache LRU order after hits and changed-text updates", () => {
    resetMarkdownState();
    for (let index = 0; index < MARKDOWN_CACHE_LIMIT; index += 1) {
      renderMarkdownCached("lru-" + index, "v1-" + index);
    }
    expect(markdownStats().cacheSize).toBe(MARKDOWN_CACHE_LIMIT);

    renderMarkdownCached("lru-0", "v1-0");
    renderMarkdownCached("lru-1", "v2-1");
    renderMarkdownCached("lru-new", "new");
    expect(markdownStats().cacheSize).toBe(MARKDOWN_CACHE_LIMIT);

    const beforeHits = markdownStats();
    renderMarkdownCached("lru-0", "v1-0");
    renderMarkdownCached("lru-1", "v2-1");
    expect(markdownStats().parses).toBe(beforeHits.parses);
    expect(markdownStats().cacheHits).toBe(beforeHits.cacheHits + 2);

    const beforeEvicted = markdownStats();
    renderMarkdownCached("lru-2", "v1-2");
    expect(markdownStats().parses).toBe(beforeEvicted.parses + 1);
    expect(markdownStats().cacheSize).toBe(MARKDOWN_CACHE_LIMIT);
  });

  it("allows only fenced-code language classes and strips arbitrary classes", () => {
    expect(MARKDOWN_ALLOWED_ATTR).not.toContain("class");
    const html = renderMarkdown(
      [
        '<p class="auth-overlay visible">blocked</p>',
        "",
        '<code class="evil">raw code</code>',
        "",
        '<code class="language-js evil">mixed class</code>',
        "",
        '<pre class="language-py">snippet</pre>',
        "",
        "```js",
        "const x = 1;",
        "```",
      ].join("\n"),
    );
    const dom = asDom(html);
    expect(dom.querySelector(".auth-overlay")).toBeNull();
    expect(html).not.toContain("auth-overlay");
    expect(dom.querySelector("p")).not.toHaveAttribute("class");
    expect(dom.querySelector("code.evil")).toBeNull();
    expect(dom.querySelector("code.language-js.evil")).toBeNull();
    expect(dom.querySelector("pre.language-py")).toHaveTextContent("snippet");
    expect(dom.querySelector("code.language-js")).toHaveTextContent("const x = 1;");
  });

  it("marks all https:/http: schemes and protocol-relative links as external", () => {
    const html = renderMarkdown(
      [
        "[bare-https](https:evil.example)",
        "[one-slash](http:/evil.example)",
        "[protocol-relative](//host.example/path)",
        "[full](https://good.example)",
        "[anchor](#section)",
      ].join(" "),
    );
    const dom = asDom(html);
    for (const href of [
      "https:evil.example",
      "http:/evil.example",
      "//host.example/path",
      "https://good.example",
    ]) {
      const link = dom.querySelector(`a[href="${href}"]`);
      expect(link, "missing link " + href).not.toBeNull();
      expect(link).toHaveAttribute("target", "_blank");
      expect(link).toHaveAttribute("rel", "noopener noreferrer");
    }
    const anchor = dom.querySelector('a[href="#section"]');
    expect(anchor).not.toHaveAttribute("target");
    expect(anchor).not.toHaveAttribute("rel");
  });

  it("uses a strict allowlist that forbids forms, media and active elements", () => {
    expect(MARKDOWN_ALLOWED_TAGS).not.toContain("script");
    expect(MARKDOWN_ALLOWED_TAGS).not.toContain("style");
    expect(MARKDOWN_ALLOWED_TAGS).not.toContain("iframe");
    expect(MARKDOWN_ALLOWED_TAGS).not.toContain("img");
    expect(MARKDOWN_ALLOWED_TAGS).not.toContain("svg");
    expect(MARKDOWN_ALLOWED_TAGS).not.toContain("math");
    expect(MARKDOWN_ALLOWED_TAGS).not.toContain("form");
    expect(MARKDOWN_ALLOWED_ATTR).not.toContain("style");
    expect(MARKDOWN_ALLOWED_ATTR).not.toContain("src");
    expect(STREAM_MARKDOWN_INTERVAL_MS).toBeGreaterThan(0);

    const html = renderMarkdown(
      [
        "<form action=\"/x\"><input name=\"q\"><button>Send</button></form>",
        "",
        "<img src=x onerror=\"window.__xss = 1\">",
        "",
        "<svg><script>window.__xss = 2</script></svg>",
        "",
        "<math><mi href=\"javascript:alert(1)\">x</mi></math>",
        "",
        "<style>body { display: none; }</style>",
        "",
        "<p style=\"color: red\" onclick=\"window.__xss = 3\" onmouseover=\"x\">visible text</p>",
        "",
        "<a href=\"javascript:alert(1)\" onfocus=\"x\">link</a>",
      ].join("\n"),
    );
    const dom = asDom(html);
    for (const selector of [
      "form",
      "input",
      "button",
      "img",
      "svg",
      "math",
      "style",
      "script",
      "iframe",
    ]) {
      expect(dom.querySelector(selector)).toBeNull();
    }
    const visible = Array.from(dom.querySelectorAll("p")).find((p) =>
      p.textContent.includes("visible text"),
    );
    expect(visible).not.toBeUndefined();
    expect(visible).not.toHaveAttribute("style");
    expect(visible).not.toHaveAttribute("onclick");
    expect(visible).not.toHaveAttribute("onmouseover");
    for (const element of [dom, ...dom.querySelectorAll("*")]) {
      for (const attribute of Array.from(element.attributes || [])) {
        expect(attribute.name).not.toMatch(/^on/i);
        expect(attribute.name).not.toBe("style");
        expect(attribute.name).not.toBe("src");
      }
    }
    expect(html).not.toMatch(/on(error|click|mouseover|load|focus)\s*=/i);
    expect(html).not.toMatch(/javascript:/i);
  });

  it("caches closed-entry renders by key and text with bounded LRU eviction", () => {
    const first = renderMarkdownCached("entry-a", "**hello**");
    expect(asDom(first).querySelector("strong")).toHaveTextContent("hello");
    expect(markdownStats()).toMatchObject({
      parses: 1,
      cacheHits: 0,
      cacheMisses: 1,
      cacheSize: 1,
    });

    const hit = renderMarkdownCached("entry-a", "**hello**");
    expect(hit).toBe(first);
    expect(markdownStats()).toMatchObject({
      parses: 1,
      cacheHits: 1,
      cacheMisses: 1,
    });

    const changed = renderMarkdownCached("entry-a", "**changed**");
    expect(changed).not.toBe(first);
    expect(asDom(changed).querySelector("strong")).toHaveTextContent("changed");
    expect(markdownStats()).toMatchObject({
      parses: 2,
      cacheHits: 1,
      cacheMisses: 2,
      cacheSize: 1,
    });

    clearMarkdownCache();
    resetMarkdownState();
    for (let index = 0; index < MARKDOWN_CACHE_LIMIT + 3; index += 1) {
      renderMarkdownCached("key-" + index, "item " + index);
    }
    expect(markdownStats().cacheSize).toBe(MARKDOWN_CACHE_LIMIT);
    expect(markdownStats().parses).toBe(MARKDOWN_CACHE_LIMIT + 3);

    const retainedStart = 3;
    const hitStatsBefore = markdownStats();
    renderMarkdownCached("key-" + (MARKDOWN_CACHE_LIMIT + 2), "item " + (MARKDOWN_CACHE_LIMIT + 2));
    expect(markdownStats().cacheHits).toBe(hitStatsBefore.cacheHits + 1);
    expect(markdownStats().parses).toBe(hitStatsBefore.parses);

    renderMarkdownCached("key-" + retainedStart, "item " + retainedStart);
    expect(markdownStats().cacheHits).toBe(hitStatsBefore.cacheHits + 2);
    expect(markdownStats().parses).toBe(hitStatsBefore.parses);

    renderMarkdownCached("key-0", "item 0");
    expect(markdownStats().parses).toBe(hitStatsBefore.parses + 1);
    expect(markdownStats().cacheSize).toBeLessThanOrEqual(MARKDOWN_CACHE_LIMIT);
  });
});
