import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { render, waitFor } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, describe, expect, it, vi } from "vitest";
import MarkdownText from "../src/lib/MarkdownText.svelte";
import { highlight_code, initSync } from "../wasm/transcript_core.js";
import {
  HIGHLIGHT_THEME,
  hasCodeHighlighter,
  highlightBlock,
  setCodeHighlighter,
} from "../src/lib/highlight.js";
import {
  STREAM_MARKDOWN_INTERVAL_MS,
  markdownStats,
  renderMarkdown,
  renderMarkdownCached,
  resetMarkdownState,
} from "../src/lib/markdown.js";

const HUB_ROOT = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const WASM_PATH = path.join(HUB_ROOT, "wasm", "transcript_core_bg.wasm");
initSync({ module: new WebAssembly.Module(readFileSync(WASM_PATH)) });

const RUST = "fn main() {\n    let x = 1;\n}\n";
const SAMPLES = {
  rust: RUST,
  js: "const a = `x${1}`;\nfunction f(b) { return b / 2; }\n",
  python: "def f(x: int) -> str:\n    # c\n    return f'v={x!r}'\n",
  json: '{"a": [1, true, null, "s"]}\n',
  bash: '#!/bin/bash\necho "hi" | grep -v x\n',
  yaml: "a: 1\nb:\n  - c\n",
  html: '<div class="a">&amp;text</div>\n',
  css: ".a { color: #fff; margin: 1px 2px; }\n",
  c: "#include <stdio.h>\nint main(void) { return 0; }\n",
  go: 'package main\nfunc main() { x := 1 }\n',
  diff: "--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new\n",
  sql: "SELECT a FROM t WHERE b = 'c' AND d > 2;\n",
  // Embedded tags are the base0F scopes the rest of the samples never reach.
  php: "<?php echo 1; ?>\n",
  asp: "<% x = 1 %>\n",
};

// Every foreground base16-ocean.dark sets for a scope, which is what
// `src/app.css` must carry a `.hl-<rrggbb>` rule for (the Rust core test
// `the_dark_theme_foregrounds_match_the_hub_stylesheet_palette` pins the theme
// side of this list).
const DARK_PALETTE = [
  "2b303b",
  "4f5b66",
  "565656",
  "65737e",
  "8fa1b3",
  "967efb",
  "96b5b4",
  "a3be8c",
  "a6e22e",
  "ab7967",
  "b48ead",
  "bf616a",
  "c0c5ce",
  "d08770",
  "ebcb8b",
  "eff1f5",
  "f92672",
];

function asDom(html) {
  const root = document.createElement("div");
  root.innerHTML = html;
  return root;
}

function fenced(lang, body) {
  return "```" + lang + "\n" + body + "```";
}

describe("hub code-block highlighting", () => {
  afterEach(() => {
    setCodeHighlighter(null);
    resetMarkdownState();
  });

  it("highlights a known language through the shared wasm highlighter", () => {
    setCodeHighlighter(highlight_code);
    expect(hasCodeHighlighter()).toBe(true);

    const dom = asDom(renderMarkdown(fenced("rust", RUST)));
    const code = dom.querySelector("pre > code");
    expect(code).toHaveClass("language-rust");
    expect(code.textContent).toBe(RUST);

    const spans = Array.from(code.querySelectorAll("span"));
    expect(spans.length).toBeGreaterThan(1);
    const classes = new Set(spans.map((span) => span.getAttribute("class")));
    expect(classes.size).toBeGreaterThan(1);
    for (const cls of classes) {
      expect(cls).toMatch(/^hl-[0-9a-f]{6}$/);
    }
    // Every span carries its colour class and nothing else.
    for (const span of spans) {
      expect(span.attributes).toHaveLength(1);
    }
  });

  it("renders an unknown language and an absent one as plain text", () => {
    setCodeHighlighter(highlight_code);

    for (const source of [fenced("not-a-language", RUST), fenced("", RUST)]) {
      const dom = asDom(renderMarkdown(source));
      const code = dom.querySelector("pre > code");
      expect(code.querySelector("span")).toBeNull();
      expect(code.textContent).toBe(RUST);
    }
    expect(
      asDom(renderMarkdown(fenced("not-a-language", RUST))).querySelector("code")
        .textContent,
    ).toBe(asDom(renderMarkdown(fenced("", RUST))).querySelector("code").textContent);
  });

  it("renders plain text until a highlighter is installed, and after one fails", () => {
    expect(hasCodeHighlighter()).toBe(false);
    const plain = asDom(renderMarkdown(fenced("rust", RUST)));
    expect(plain.querySelector("pre > code span")).toBeNull();
    expect(plain.querySelector("pre > code.language-rust").textContent).toBe(RUST);

    const warn = console.warn;
    console.warn = () => {};
    try {
      setCodeHighlighter(() => {
        throw new Error("highlighter exploded");
      });
      const fallback = asDom(renderMarkdown(fenced("rust", RUST)));
      expect(fallback.querySelector("pre > code span")).toBeNull();
      expect(fallback.querySelector("pre > code").textContent).toBe(RUST);
    } finally {
      console.warn = warn;
    }
  });

  it("recolours a block rendered plain once a highlighter is installed", async () => {
    setCodeHighlighter(null);
    // The markdown cache must not keep serving the plain HTML either.
    expect(renderMarkdownCached("late-block", fenced("rust", RUST))).not.toContain(
      "<span",
    );

    const { container } = render(MarkdownText, {
      props: { text: fenced("rust", RUST), entryKey: "late-message" },
    });
    expect(container.querySelector("pre > code span")).toBeNull();
    expect(container.querySelector("pre > code").textContent).toBe(RUST);

    setCodeHighlighter(highlight_code);
    await waitFor(() => {
      expect(container.querySelector("pre > code span")).not.toBeNull();
    });
    expect(renderMarkdownCached("late-block", fenced("rust", RUST))).toContain(
      'class="hl-',
    );
  });

  it("keeps a streamed block's text identical as it grows", () => {
    setCodeHighlighter(highlight_code);
    const lines = RUST.split("\n").slice(0, -1);
    for (let count = 1; count <= lines.length; count += 1) {
      const partial = lines.slice(0, count).join("\n") + "\n";
      const code = asDom(renderMarkdown(fenced("rust", partial))).querySelector(
        "pre > code",
      );
      expect(code.textContent).toBe(partial);
    }
  });

  it("highlights a streaming block only once its closing fence arrives", () => {
    let calls = 0;
    setCodeHighlighter((lang, code, theme) => {
      calls += 1;
      return highlight_code(lang, code, theme);
    });

    const open = "```rust\nfn main() {\n    let x = 1;\n";
    const plain = asDom(renderMarkdown(open, { streaming: true })).querySelector(
      "pre > code",
    );
    expect(plain).toHaveClass("language-rust");
    expect(plain.querySelector("span")).toBeNull();
    expect(plain.textContent).toBe("fn main() {\n    let x = 1;\n");
    expect(calls).toBe(0);

    const lit = asDom(
      renderMarkdown(open + "}\n```", { streaming: true }),
    ).querySelector("pre > code");
    expect(lit.querySelectorAll("span").length).toBeGreaterThan(1);
    expect(lit.textContent).toBe(RUST);
    expect(calls).toBe(1);

    // A reply whose last fence never closed still colours once it is final.
    const final = asDom(renderMarkdown(open)).querySelector("pre > code");
    expect(final.querySelectorAll("span").length).toBeGreaterThan(1);
    expect(calls).toBe(2);

    // A closed block ahead of the open one keeps its colour while streaming.
    calls = 0;
    const mixed = asDom(
      renderMarkdown(fenced("rust", RUST) + "\n\nprose\n\n```js\nconst a = 1;\n", {
        streaming: true,
      }),
    ).querySelectorAll("pre > code");
    expect(mixed[0].querySelectorAll("span").length).toBeGreaterThan(1);
    expect(mixed[1].querySelector("span")).toBeNull();
    expect(calls).toBe(1);

    // An indented code block has no closing fence and is never withheld.
    calls = 0;
    renderMarkdown("    let x = 1;\n", { streaming: true });
    expect(calls).toBe(1);
  });

  it("does not highlight a streaming block's growth in MarkdownText", async () => {
    vi.useFakeTimers();
    try {
      let calls = 0;
      setCodeHighlighter((lang, code, theme) => {
        calls += 1;
        return highlight_code(lang, code, theme);
      });
      const open = "```rust\nfn main() {\n";
      const view = render(MarkdownText, {
        props: { text: open, streaming: true, entryKey: "stream-open-block" },
      });
      await tick();
      await view.rerender({
        text: open + "    let x = 1;\n",
        streaming: true,
        entryKey: "stream-open-block",
      });
      await tick();
      expect(markdownStats().parses).toBe(0);
      await vi.advanceTimersByTimeAsync(STREAM_MARKDOWN_INTERVAL_MS);
      await tick();
      expect(markdownStats().parses).toBe(1);
      expect(view.container.querySelector("pre > code span")).toBeNull();
      expect(view.container.querySelector("pre > code").textContent).toBe(
        "fn main() {\n    let x = 1;\n",
      );
      expect(calls).toBe(0);

      const closed = fenced("rust", RUST);
      await view.rerender({
        text: closed,
        streaming: true,
        entryKey: "stream-open-block",
      });
      await tick();
      await vi.advanceTimersByTimeAsync(STREAM_MARKDOWN_INTERVAL_MS);
      await tick();
      expect(markdownStats().parses).toBe(2);
      expect(view.container.querySelectorAll("pre > code span").length).toBeGreaterThan(1);
      expect(view.container.querySelector("pre > code").textContent).toBe(RUST);
      expect(calls).toBe(1);

      await view.rerender({
        text: closed,
        streaming: false,
        entryKey: "stream-open-block",
      });
      await tick();
      expect(view.container.querySelectorAll("pre > code span").length).toBeGreaterThan(1);
      view.unmount();
    } finally {
      vi.useRealTimers();
    }
  });

  it("falls back to plain text when the highlighter answers with no text", () => {
    for (const answer of [
      '{"lines":[]}',
      '{"lines":[[]]}',
      '{"lines":[[{"fg":"#c0c5ce","text":"other"}]]}',
      '{"lines":[[{"fg":"red","text":"fn main() {\\n    let x = 1;\\n}\\n"}]]}',
    ]) {
      setCodeHighlighter(() => answer);
      const code = asDom(renderMarkdown(fenced("rust", RUST))).querySelector(
        "pre > code",
      );
      expect(code.querySelector("span"), answer).toBeNull();
      expect(code.textContent, answer).toBe(RUST);
    }
  });

  it("reports a failing highlighter once until another one is installed", () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      setCodeHighlighter(() => {
        throw new Error("boom");
      });
      renderMarkdown(fenced("rust", RUST));
      renderMarkdown(fenced("rust", RUST));
      expect(warn).toHaveBeenCalledTimes(1);

      setCodeHighlighter(() => {
        throw new Error("boom again");
      });
      renderMarkdown(fenced("rust", RUST));
      expect(warn).toHaveBeenCalledTimes(2);
    } finally {
      warn.mockRestore();
    }
  });

  it("keeps raw model HTML inert next to highlighted spans", () => {
    setCodeHighlighter(highlight_code);
    const html = renderMarkdown(
      [
        '<span class="hl-ff0000" onclick="window.__xss = 1">raw</span>',
        "",
        "<span style=\"color: red\">styled</span>",
        "",
        fenced("rust", RUST),
      ].join("\n"),
    );
    const dom = asDom(html);
    expect(html).not.toMatch(/onclick\s*=/i);
    expect(html).not.toContain("style=");
    expect(dom.textContent).toContain("raw");
    expect(dom.textContent).toContain("styled");
    expect(dom.querySelector("pre > code span")).not.toBeNull();
  });

  it("colours every span with a class the hub's stylesheet defines", () => {
    setCodeHighlighter(highlight_code);
    const css = readFileSync(path.join(HUB_ROOT, "src", "app.css"), "utf8");
    const defined = new Set(
      Array.from(css.matchAll(/\.hl-([0-9a-f]{6})\b/g), (match) => match[1]),
    );
    expect([...defined].sort()).toEqual(DARK_PALETTE);

    for (const [lang, body] of Object.entries(SAMPLES)) {
      const block = highlightBlock(lang, body, HIGHLIGHT_THEME);
      expect(block, `no rows for ${lang}`).not.toBeNull();
      expect(block.plain, `${lang} reported as plain`).toBe(false);
      const text = block.rows.flat().map((span) => span.text).join("");
      expect(text, `text changed for ${lang}`).toBe(body);
      for (const span of block.rows.flat()) {
        expect(
          defined.has(span.fg.slice(1)),
          `app.css has no .hl-${span.fg.slice(1)} rule for ${lang}`,
        ).toBe(true);
      }
    }
  });
});
