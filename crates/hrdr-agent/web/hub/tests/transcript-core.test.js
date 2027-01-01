// @vitest-environment node
import { afterEach, describe, expect, it } from "vitest";
import {
  TRANSCRIPT_CORE_STAGE,
  TranscriptCoreLoadError,
  loadTranscriptCore,
} from "../src/lib/transcript-core.js";
import {
  hasCodeHighlighter,
  highlightBlock,
  setCodeHighlighter,
} from "../src/lib/highlight.js";

const GLUE_URL = "/assets/transcript_core-abc123.js";
const WASM_URL = "/assets/transcript_core_bg-def456.wasm";
const HIGHLIGHT_JSON =
  '{"lines":[[{"fg":"#c0c5ce","text":"fn main() {}"}]],"plain":false}';

function okResponse() {
  const bytes = new Uint8Array([0x00, 0x61, 0x73, 0x6d]);
  return {
    ok: true,
    status: 200,
    arrayBuffer: async () => bytes.buffer,
  };
}

function fakeGlue({ init } = {}) {
  return {
    default: init ?? (async () => ({})),
    highlight_code: () => HIGHLIGHT_JSON,
    Transcript: class FakeTranscript {},
  };
}

async function rejected(run) {
  try {
    await run();
  } catch (err) {
    return err;
  }
  throw new Error("expected the load to reject");
}

describe("shared transcript core loader", () => {
  afterEach(() => {
    setCodeHighlighter(null);
  });

  it("installs the wasm code highlighter once the module is instantiated", async () => {
    const steps = [];
    const glue = fakeGlue({
      init: async (input) => {
        steps.push(["init", input.module_or_path]);
      },
    });
    const response = okResponse();
    const result = await loadTranscriptCore({
      glueUrl: GLUE_URL,
      wasmUrl: WASM_URL,
      importModule: async (url) => {
        steps.push(["import", url]);
        return glue;
      },
      fetchModule: async (url) => {
        steps.push(["fetch", url]);
        return response;
      },
    });

    expect(steps).toEqual([
      ["import", GLUE_URL],
      ["fetch", WASM_URL],
      ["init", response],
    ]);
    expect(result.Transcript).toBe(glue.Transcript);
    expect(result.highlight_code).toBe(glue.highlight_code);
    expect(hasCodeHighlighter()).toBe(true);
    expect(highlightBlock("rust", "fn main() {}")).toEqual({
      rows: [[{ fg: "#c0c5ce", text: "fn main() {}" }]],
      plain: false,
    });
  });

  it("reports the module stage when the glue script cannot be loaded", async () => {
    const err = await rejected(() =>
      loadTranscriptCore({
        glueUrl: GLUE_URL,
        wasmUrl: WASM_URL,
        importModule: async () => {
          throw new TypeError("Failed to fetch dynamically imported module");
        },
        fetchModule: async () => {
          throw new Error("wasm must not be fetched after the script fails");
        },
      }),
    );
    expect(err).toBeInstanceOf(TranscriptCoreLoadError);
    expect(err.stage).toBe(TRANSCRIPT_CORE_STAGE.MODULE);
    expect(err.message).toContain("could not load the module script");
    expect(err.message).toContain("Failed to fetch dynamically imported module");
    expect(err.cause).toBeInstanceOf(TypeError);
    expect(hasCodeHighlighter()).toBe(false);
  });

  it("reports the module stage when the glue lacks the core exports", async () => {
    for (const glue of [{}, { default: async () => ({}) }]) {
      const err = await rejected(() =>
        loadTranscriptCore({
          glueUrl: GLUE_URL,
          wasmUrl: WASM_URL,
          importModule: async () => glue,
          fetchModule: async () => okResponse(),
        }),
      );
      expect(err).toBeInstanceOf(TranscriptCoreLoadError);
      expect(err.stage).toBe(TRANSCRIPT_CORE_STAGE.MODULE);
      expect(err.message).toContain(GLUE_URL);
      expect(hasCodeHighlighter()).toBe(false);
    }
  });

  it("reports the fetch stage when the wasm module answers with an error", async () => {
    const err = await rejected(() =>
      loadTranscriptCore({
        glueUrl: GLUE_URL,
        wasmUrl: WASM_URL,
        importModule: async () => fakeGlue(),
        fetchModule: async () => ({ ok: false, status: 404 }),
      }),
    );
    expect(err).toBeInstanceOf(TranscriptCoreLoadError);
    expect(err.stage).toBe(TRANSCRIPT_CORE_STAGE.FETCH);
    expect(err.message).toContain(WASM_URL);
    expect(err.message).toContain("HTTP 404");
    expect(hasCodeHighlighter()).toBe(false);
  });

  it("reports the fetch stage when the wasm fetch rejects", async () => {
    const err = await rejected(() =>
      loadTranscriptCore({
        glueUrl: GLUE_URL,
        wasmUrl: WASM_URL,
        importModule: async () => fakeGlue(),
        fetchModule: async () => {
          throw new TypeError("Failed to fetch");
        },
      }),
    );
    expect(err).toBeInstanceOf(TranscriptCoreLoadError);
    expect(err.stage).toBe(TRANSCRIPT_CORE_STAGE.FETCH);
    expect(err.message).toContain(WASM_URL);
    expect(err.message).toContain("Failed to fetch");
    expect(err.cause).toBeInstanceOf(TypeError);
    expect(hasCodeHighlighter()).toBe(false);
  });

  it("reports the compile stage when the wasm module does not instantiate", async () => {
    const err = await rejected(() =>
      loadTranscriptCore({
        glueUrl: GLUE_URL,
        wasmUrl: WASM_URL,
        importModule: async () =>
          fakeGlue({
            init: async () => {
              throw new WebAssembly.CompileError("expected valid wasm");
            },
          }),
        fetchModule: async () => okResponse(),
      }),
    );
    expect(err).toBeInstanceOf(TranscriptCoreLoadError);
    expect(err.stage).toBe(TRANSCRIPT_CORE_STAGE.COMPILE);
    expect(err.message).toContain("failed to compile");
    expect(err.message).toContain("expected valid wasm");
    expect(err.cause).toBeInstanceOf(WebAssembly.CompileError);
    expect(hasCodeHighlighter()).toBe(false);
  });
});
