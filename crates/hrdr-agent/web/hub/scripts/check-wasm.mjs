// Rebuild the transcript-core WebAssembly artifact with the pinned toolchain
// into a temp directory and compare it byte for byte with the checked-in
// artifact in `web/hub/wasm/`. A stale, hand-edited or differently-built
// artifact fails the check.

import { mkdtemp, readdir, readFile, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  WASM_ARTIFACTS,
  WASM_DIR,
  buildWasm,
  sizeBudgetIssues,
} from "./build-wasm.mjs";

async function listRelativeFiles(dir, prefix = "") {
  const entries = await readdir(dir, { withFileTypes: true });
  const files = [];
  for (const entry of entries) {
    const relative = prefix ? path.posix.join(prefix, entry.name) : entry.name;
    if (entry.isDirectory()) {
      files.push(...(await listRelativeFiles(path.join(dir, entry.name), relative)));
    } else if (entry.isFile()) {
      files.push(relative);
    }
  }
  return files.sort();
}

async function compareWasmDirs(expectedDir, actualDir) {
  const issues = [];
  let expectedFiles;
  try {
    expectedFiles = new Set(await listRelativeFiles(expectedDir));
  } catch (err) {
    return [`checked-in transcript WASM artifact directory is missing: ${err.message}`];
  }
  const actualFiles = new Set(await listRelativeFiles(actualDir));
  for (const file of actualFiles) {
    if (!expectedFiles.has(file)) {
      issues.push(`checked-in output is missing ${file}`);
    }
  }
  for (const file of expectedFiles) {
    if (!actualFiles.has(file)) {
      issues.push(`checked-in output has unexpected file ${file}`);
    }
  }
  for (const file of WASM_ARTIFACTS) {
    if (!expectedFiles.has(file) || !actualFiles.has(file)) {
      continue;
    }
    const [expected, actual] = await Promise.all([
      readFile(path.join(expectedDir, file)),
      readFile(path.join(actualDir, file)),
    ]);
    if (!expected.equals(actual)) {
      issues.push(`checked-in output is stale or not reproducible: ${file}`);
    }
  }
  return issues;
}

export async function checkWasm({ expectedDir = WASM_DIR } = {}) {
  const tempRoot = await mkdtemp(path.join(os.tmpdir(), "hrdr-hub-wasm-"));
  try {
    const freshDir = path.join(tempRoot, "fresh");
    const { sizes } = await buildWasm({ outDir: freshDir });
    const issues = await compareWasmDirs(expectedDir, freshDir);
    issues.push(...sizeBudgetIssues(sizes));
    return { issues, sizes };
  } finally {
    await rm(tempRoot, { recursive: true, force: true });
  }
}

async function main() {
  const outIndex = process.argv.indexOf("--dir");
  const expectedDir =
    outIndex !== -1 && process.argv[outIndex + 1]
      ? path.resolve(process.argv[outIndex + 1])
      : WASM_DIR;
  const { issues, sizes } = await checkWasm({ expectedDir });
  console.log(
    `transcript WASM artifact: wasm=${sizes["transcript_core_bg.wasm"]} bytes glue=${sizes["transcript_core.js"]} bytes`,
  );
  if (issues.length > 0) {
    console.error("hrdr hub transcript WASM artifact is not fresh:");
    for (const issue of issues) {
      console.error(`- ${issue}`);
    }
    process.exit(1);
  }
  console.log("hrdr hub transcript WASM artifact is fresh and reproducible");
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch((err) => {
    console.error(err);
    process.exit(1);
  });
}
