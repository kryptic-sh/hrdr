// @vitest-environment node
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { cp, mkdtemp, readdir, readFile, rm, unlink, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { afterEach, describe, it } from "vitest";

const HUB_DIR = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const DIST_DIR = path.join(HUB_DIR, "dist");
const CHECK_SCRIPT = path.join(HUB_DIR, "scripts", "check-build.mjs");
const tempDirs = [];

async function copyDist() {
  const root = await mkdtemp(path.join(os.tmpdir(), "hrdr-hub-pwa-freshness-"));
  tempDirs.push(root);
  const copy = path.join(root, "dist");
  await cp(DIST_DIR, copy, { recursive: true });
  return copy;
}

function runCheck(distDir) {
  return spawnSync(
    process.execPath,
    [CHECK_SCRIPT, "--dist", distDir],
    { cwd: HUB_DIR, encoding: "utf8" },
  );
}

afterEach(async () => {
  for (const dir of tempDirs.splice(0)) {
    await rm(dir, { recursive: true, force: true });
  }
});

describe("checked-in PWA build freshness gate", () => {
  it("passes for an untouched copy of the checked-in build", async () => {
    const copy = await copyDist();
    const result = runCheck(copy);
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /checked-in build is fresh/);
  });

  it("fails when a built file is stale or mutated", async () => {
    const copy = await copyDist();
    const indexPath = path.join(copy, "index.html");
    const original = await readFile(indexPath, "utf8");
    await writeFile(indexPath, original + "\n<!-- mutated -->\n");
    const result = runCheck(copy);
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /stale or mutated: index\.html/);
  });

  it("fails when a built asset is missing", async () => {
    const copy = await copyDist();
    const assetDir = path.join(copy, "assets");
    const entries = await readdir(assetDir, { withFileTypes: true });
    const assetName = entries.find((entry) => entry.isFile()).name;
    await unlink(path.join(assetDir, assetName));
    const result = runCheck(copy);
    assert.notEqual(result.status, 0);
    const escaped = assetName.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    assert.match(result.stderr, new RegExp(`missing assets/${escaped}`));
  });

  it("fails when the checked-in build has an unexpected file", async () => {
    const copy = await copyDist();
    await writeFile(path.join(copy, "stale-extra.txt"), "unexpected");
    const result = runCheck(copy);
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /unexpected file stale-extra\.txt/);
  });

  it("fails when the checked-in transcript-core wasm is stale", async () => {
    const copy = await copyDist();
    const assetDir = path.join(copy, "assets");
    const entries = await readdir(assetDir);
    const wasmName = entries.find((entry) =>
      /^transcript_core_bg-[A-Za-z0-9_-]+\.wasm$/.test(entry),
    );
    assert.ok(wasmName, "checked-in build must carry the transcript-core wasm");
    const wasmPath = path.join(assetDir, wasmName);
    const bytes = Buffer.from(await readFile(wasmPath));
    bytes[bytes.length - 1] ^= 0xff;
    await writeFile(wasmPath, bytes);
    const result = runCheck(copy);
    assert.notEqual(result.status, 0);
    const escaped = wasmName.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    assert.match(result.stderr, new RegExp(`stale or mutated: assets/${escaped}`));
  });

  it("fails when the checked-in output directory is missing", async () => {
    const root = await mkdtemp(path.join(os.tmpdir(), "hrdr-hub-pwa-freshness-"));
    tempDirs.push(root);
    const result = runCheck(path.join(root, "missing-dist"));
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /checked-in output directory is missing/);
  });
});
