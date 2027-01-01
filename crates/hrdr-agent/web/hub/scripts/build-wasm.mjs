// Deterministic build of the transcript-core WebAssembly artifact for the hub
// PWA. Reproducibility depends on every input here being pinned:
//
// - rustc 1.100.1 (`wasm32-unknown-unknown`) and a release profile with LTO,
//   one codegen unit, panic=abort, opt-level "s" and stripped debug info;
// - wasm-bindgen-cli 0.2.131, matching the crate's exact dependency version;
// - path remapping for the Cargo home, the toolchain sysroot and the workspace
//   root, so no machine-specific path reaches the module bytes.
//
// The checked-in output lives in `web/hub/wasm/` (`transcript_core.js` and
// `transcript_core_bg.wasm`); `scripts/check-wasm.mjs` rebuilds into a temp
// directory and fails when the checked-in bytes differ.

import { spawnSync } from "node:child_process";
import { mkdir, mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const HUB_ROOT = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const REPO_ROOT = path.resolve(HUB_ROOT, "..", "..", "..", "..");

export const WASM_DIR = path.join(HUB_ROOT, "wasm");
export const WASM_ARTIFACTS = ["transcript_core.js", "transcript_core_bg.wasm"];
export const RUST_TOOLCHAIN = "1.100.1";
export const WASM_BINDGEN_VERSION = "0.2.131";
export const WASM_TARGET = "wasm32-unknown-unknown";

// Bounded artifact size: enough room for the core's entries, wrappers, activity
// sections and the shared code highlighter, tight enough to catch an accidental
// dependency or a lost release profile. The measured size is reported by
// `scripts/check-wasm.mjs`.
//
// The code highlighter (syntect, whose bundled syntax set is a compressed
// grammar dump) is most of the module: it took the wasm from about 250 KB to
// about 1.8 MB, so the ceiling covers it with headroom.
export const MAX_WASM_BYTES = 2 * 1024 * 1024;
export const MAX_GLUE_BYTES = 16 * 1024;

function run(command, args, options = {}) {
  const result = spawnSync(command, args, {
    encoding: "utf8",
    ...options,
  });
  if (result.error) {
    throw new Error(`failed to run ${command}: ${result.error.message}`);
  }
  if (result.status !== 0) {
    throw new Error(
      `${command} ${args.join(" ")} exited ${result.status}: ${(result.stderr || result.stdout).trim()}`,
    );
  }
  return result.stdout;
}

function checkToolchain() {
  try {
    run("rustup", ["run", RUST_TOOLCHAIN, "rustc", "--version"]);
  } catch (err) {
    throw new Error(
      `pinned Rust toolchain ${RUST_TOOLCHAIN} is unavailable (${err.message}); install it with ` +
        `\`rustup toolchain install ${RUST_TOOLCHAIN} --profile minimal --target ${WASM_TARGET}\``,
    );
  }
  const targets = run("rustup", ["target", "list", "--installed", "--toolchain", RUST_TOOLCHAIN]);
  if (!targets.split(/\s+/).includes(WASM_TARGET)) {
    throw new Error(
      `pinned Rust toolchain ${RUST_TOOLCHAIN} lacks the ${WASM_TARGET} target; add it with ` +
        `\`rustup target add ${WASM_TARGET} --toolchain ${RUST_TOOLCHAIN}\``,
    );
  }
}

function checkWasmBindgen() {
  let output;
  try {
    output = run("wasm-bindgen", ["--version"]);
  } catch (err) {
    throw new Error(
      `wasm-bindgen CLI ${WASM_BINDGEN_VERSION} is unavailable (${err.message}); install it with ` +
        `\`cargo install wasm-bindgen-cli --version ${WASM_BINDGEN_VERSION}\``,
    );
  }
  const match = output.trim().match(/^wasm-bindgen\s+(\S+)$/);
  if (!match || match[1] !== WASM_BINDGEN_VERSION) {
    throw new Error(
      `wasm-bindgen CLI must be exactly ${WASM_BINDGEN_VERSION}, found ${output.trim()}; ` +
        `install it with \`cargo install wasm-bindgen-cli --version ${WASM_BINDGEN_VERSION}\``,
    );
  }
}

async function checkLockedCrateVersion() {
  const lock = await readFile(path.join(REPO_ROOT, "Cargo.lock"), "utf8");
  const entry = `name = "wasm-bindgen"\nversion = "${WASM_BINDGEN_VERSION}"`;
  if (!lock.includes(entry)) {
    throw new Error(
      `Cargo.lock does not resolve wasm-bindgen ${WASM_BINDGEN_VERSION}; ` +
        "the bridge crate and the CLI must pin the same version",
    );
  }
}

function buildEnvironment(sysroot) {
  const cargoHome = process.env.CARGO_HOME || path.join(os.homedir(), ".cargo");
  // Override RUSTFLAGS rather than append, so an ambient flag cannot change
  // the artifact bytes; the bridge is linted by the native clippy gate.
  const remapFlags = [
    `--remap-path-prefix=${cargoHome}=/cargo-home`,
    `--remap-path-prefix=${sysroot}=/rustc-sysroot`,
    `--remap-path-prefix=${REPO_ROOT}=/hrdr`,
  ].join(" ");
  const env = { ...process.env };
  // Cargo prefers CARGO_ENCODED_RUSTFLAGS over RUSTFLAGS, so an ambient value
  // would silently drop the remap flags.
  delete env.CARGO_ENCODED_RUSTFLAGS;
  return {
    ...env,
    RUSTFLAGS: remapFlags,
    CARGO_TERM_COLOR: "never",
    CARGO_PROFILE_RELEASE_LTO: "true",
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS: "1",
    CARGO_PROFILE_RELEASE_PANIC: "abort",
    CARGO_PROFILE_RELEASE_OPT_LEVEL: "s",
    CARGO_PROFILE_RELEASE_STRIP: "true",
    CARGO_PROFILE_RELEASE_DEBUG: "false",
  };
}

async function listFiles(dir) {
  const entries = await readdir(dir, { withFileTypes: true });
  return entries.map((entry) => entry.name).sort();
}

export async function buildWasm({ outDir = WASM_DIR } = {}) {
  checkToolchain();
  checkWasmBindgen();
  await checkLockedCrateVersion();

  const sysroot = run("rustup", ["run", RUST_TOOLCHAIN, "rustc", "--print", "sysroot"]).trim();
  const targetDir = process.env.CARGO_TARGET_DIR
    ? path.resolve(process.env.CARGO_TARGET_DIR)
    : path.join(REPO_ROOT, "target");
  const env = buildEnvironment(sysroot);

  run(
    "rustup",
    [
      "run",
      RUST_TOOLCHAIN,
      "cargo",
      "build",
      "--locked",
      "--release",
      "--target",
      WASM_TARGET,
      "-p",
      "hrdr-transcript-wasm",
    ],
    { cwd: REPO_ROOT, env },
  );

  const rawWasm = path.join(
    targetDir,
    WASM_TARGET,
    "release",
    "hrdr_transcript_wasm.wasm",
  );
  const tempOut = await mkdtemp(path.join(os.tmpdir(), "hrdr-wasm-bindgen-"));
  try {
    run("wasm-bindgen", [
      "--target",
      "web",
      "--no-typescript",
      "--out-name",
      "transcript_core",
      "--out-dir",
      tempOut,
      rawWasm,
    ]);

    const produced = await listFiles(tempOut);
    const expected = [...WASM_ARTIFACTS].sort();
    if (produced.join(",") !== expected.join(",")) {
      throw new Error(
        `wasm-bindgen produced [${produced.join(", ")}], expected [${expected.join(", ")}]`,
      );
    }

    await mkdir(outDir, { recursive: true });
    const sizes = {};
    for (const name of WASM_ARTIFACTS) {
      const bytes = await readFile(path.join(tempOut, name));
      await writeFile(path.join(outDir, name), bytes);
      sizes[name] = bytes.length;
    }
    return { outDir, sizes };
  } finally {
    await rm(tempOut, { recursive: true, force: true });
  }
}

export function sizeBudgetIssues(sizes) {
  const issues = [];
  const wasm = sizes["transcript_core_bg.wasm"];
  const glue = sizes["transcript_core.js"];
  if (wasm > MAX_WASM_BYTES) {
    issues.push(
      `transcript_core_bg.wasm is ${wasm} bytes, over the ${MAX_WASM_BYTES}-byte budget`,
    );
  }
  if (glue > MAX_GLUE_BYTES) {
    issues.push(`transcript_core.js is ${glue} bytes, over the ${MAX_GLUE_BYTES}-byte budget`);
  }
  return issues;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const outIndex = process.argv.indexOf("--out");
  const outDir =
    outIndex !== -1 && process.argv[outIndex + 1]
      ? path.resolve(process.argv[outIndex + 1])
      : WASM_DIR;
  buildWasm({ outDir }).then(
    (result) => {
      console.log(
        `Built transcript WASM artifact into ${result.outDir} (${result.sizes["transcript_core_bg.wasm"]} bytes wasm, ${result.sizes["transcript_core.js"]} bytes glue)`,
      );
    },
    (err) => {
      console.error(err);
      process.exit(1);
    },
  );
}
