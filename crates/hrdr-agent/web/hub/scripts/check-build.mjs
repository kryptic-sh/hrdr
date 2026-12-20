import { mkdtemp, readdir, readFile, rm, stat } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { buildPwa, DIST_DIR } from "./build.mjs";

async function listRelativeFiles(dir, prefix = "") {
  const entries = await readdir(dir, { withFileTypes: true });
  const files = [];
  for (const entry of entries) {
    const relative = prefix ? path.posix.join(prefix, entry.name) : entry.name;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      files.push(...(await listRelativeFiles(full, relative)));
    } else if (entry.isFile()) {
      files.push(relative);
    }
  }
  return files.sort();
}

async function isDirectory(target) {
  try {
    return (await stat(target)).isDirectory();
  } catch {
    return false;
  }
}

export async function compareBuildDirs(expectedDir, actualDir) {
  const issues = [];
  if (!(await isDirectory(expectedDir))) {
    return [`checked-in output directory is missing: ${expectedDir}`];
  }
  if (!(await isDirectory(actualDir))) {
    return [`fresh build directory is missing: ${actualDir}`];
  }
  const expectedFiles = new Set(await listRelativeFiles(expectedDir));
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
  for (const file of Array.from(actualFiles).sort()) {
    if (!expectedFiles.has(file)) {
      continue;
    }
    const [expected, actual] = await Promise.all([
      readFile(path.join(expectedDir, ...file.split("/"))),
      readFile(path.join(actualDir, ...file.split("/"))),
    ]);
    if (!expected.equals(actual)) {
      issues.push(`checked-in output is stale or mutated: ${file}`);
    }
  }
  return issues;
}

export async function checkBuild({ expectedDir = DIST_DIR } = {}) {
  const tempRoot = await mkdtemp(path.join(os.tmpdir(), "hrdr-hub-pwa-build-"));
  try {
    const freshDir = path.join(tempRoot, "fresh");
    await buildPwa({ outDir: freshDir });
    return await compareBuildDirs(expectedDir, freshDir);
  } finally {
    await rm(tempRoot, { recursive: true, force: true });
  }
}

async function main() {
  const distIndex = process.argv.indexOf("--dist");
  const expectedDir =
    distIndex !== -1 && process.argv[distIndex + 1]
      ? path.resolve(process.argv[distIndex + 1])
      : DIST_DIR;
  const issues = await checkBuild({ expectedDir });
  if (issues.length > 0) {
    console.error("hrdr hub PWA checked-in build is not fresh:");
    for (const issue of issues) {
      console.error(`- ${issue}`);
    }
    process.exit(1);
  }
  console.log("hrdr hub PWA checked-in build is fresh");
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch((err) => {
    console.error(err);
    process.exit(1);
  });
}
