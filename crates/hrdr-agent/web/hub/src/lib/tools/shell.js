// The hub's `shell` card: the command, its live output and how it ended.
//
// The shell tool writes its ending on a line of its own — `[exit status: N]`,
// or `[killed by signal: …]` when a signal stopped it (run.rs in
// crates/hrdr-tools/src/tools/shell) — and appends its own notes after that, so
// the marker is looked for on its own line anywhere in the result rather than
// only in the last few lines.

import { argString, parseArgs, splitLines } from "./args.js";
import { shellDescription } from "../presentation.js";

const EXIT_RE = /^\[exit status: (\d+)\]$/;
const SIGNAL_RE = /^\[killed by signal: (.+)\]$/;

/** How a shell call ended: `{ code, signal }`, each null when unstated. */
function shellEnding(result) {
  for (const line of splitLines(result)) {
    const exit = EXIT_RE.exec(line);
    if (exit) {
      return { code: Number(exit[1]), signal: "" };
    }
    const signal = SIGNAL_RE.exec(line);
    if (signal) {
      return { code: null, signal: signal[1] };
    }
  }
  return { code: null, signal: "" };
}

/** The `shell` detail: the command, its description and its output. */
export function shellView(item) {
  const raw = item?.args;
  const parsed = parseArgs(raw);
  // A call whose args are the command line itself (an ACP client's shape, or a
  // bare string) reads that string as the command.
  const command = parsed
    ? argString(parsed, "command")
    : String(raw ?? "").trim();
  const description = shellDescription(item?.args);
  const output = typeof item?.result === "string" ? item.result : "";
  const ending = shellEnding(output);
  return {
    command,
    description,
    output,
    lines: splitLines(output),
    exitCode: ending.code,
    signal: ending.signal,
    running: item?.status === "running",
  };
}
