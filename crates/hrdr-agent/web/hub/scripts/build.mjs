import { readdir, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { build } from "vite";
import { pwaViteConfig } from "../vite.config.js";
import {
  renderServiceWorker,
  SERVICE_WORKER_CACHE_NAME,
} from "./service-worker-template.mjs";

const HUB_ROOT = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
export const DIST_DIR = path.join(HUB_ROOT, "dist");

// Vite emits the transcript-core glue script and wasm module as content-hashed
// assets because `src/lib/transcript-core.js` imports them as URLs. build.rs
// embeds every `/assets/*` file and the service worker precaches them, so a
// build that lost either one must fail here rather than ship a PWA whose shared
// core cannot load.
const TRANSCRIPT_CORE_GLUE_RE = /^assets\/transcript_core-[A-Za-z0-9_-]+\.js$/;
const TRANSCRIPT_CORE_WASM_RE =
  /^assets\/transcript_core_bg-[A-Za-z0-9_-]+\.wasm$/;

function assertTranscriptCoreAssets(files) {
  const required = [
    ["glue script", TRANSCRIPT_CORE_GLUE_RE],
    ["wasm module", TRANSCRIPT_CORE_WASM_RE],
  ];
  for (const [label, pattern] of required) {
    if (!files.some((file) => pattern.test(file))) {
      throw new Error(
        `built hub PWA has no transcript-core ${label} under assets/ ` +
          "(check src/lib/transcript-core.js and `npm run build:wasm`)",
      );
    }
  }
}

async function listFiles(dir, prefix = "") {
  const entries = await readdir(dir, { withFileTypes: true });
  const files = [];
  for (const entry of entries) {
    const relative = prefix ? path.posix.join(prefix, entry.name) : entry.name;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      files.push(...(await listFiles(full, relative)));
    } else if (entry.isFile()) {
      files.push(relative);
    }
  }
  return files.sort();
}

export async function buildPwa({ outDir = DIST_DIR } = {}) {
  const previousNodeEnv = process.env.NODE_ENV;
  process.env.NODE_ENV = "production";
  try {
    await build({
      ...pwaViteConfig(outDir),
      configFile: false,
      mode: "production",
      logLevel: "warn",
    });
  } finally {
    if (previousNodeEnv === undefined) {
      delete process.env.NODE_ENV;
    } else {
      process.env.NODE_ENV = previousNodeEnv;
    }
  }

  const initialFiles = await listFiles(outDir);
  assertTranscriptCoreAssets(initialFiles);
  const assetPaths = initialFiles
    .filter((file) => file.startsWith("assets/"))
    .map((file) => "/" + file)
    .sort();
  const shellPaths = [
    "/",
    "/index.html",
    "/manifest.webmanifest",
    "/icon-180.png",
    "/icon-192.png",
    "/icon-512.png",
    ...assetPaths,
  ];
  await writeFile(
    path.join(outDir, "sw.js"),
    renderServiceWorker({
      cacheName: SERVICE_WORKER_CACHE_NAME,
      shellPaths,
    }),
  );
  const files = await listFiles(outDir);
  return { outDir, files, assetPaths };
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const outIndex = process.argv.indexOf("--out");
  const outDir =
    outIndex !== -1 && process.argv[outIndex + 1]
      ? path.resolve(process.argv[outIndex + 1])
      : DIST_DIR;
  buildPwa({ outDir }).then(
    (result) => {
      console.log(
        `Built hrdr hub PWA into ${result.outDir} (${result.files.length} files, ${result.assetPaths.length} assets)`,
      );
    },
    (err) => {
      console.error(err);
      process.exit(1);
    },
  );
}
