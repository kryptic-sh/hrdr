// The hub's `shell` card: the command, its live output and how it ended.
//
// The shell tool writes its ending on a line of its own — `[exit status: N]`,
// or `[killed by signal: …]` when a signal stopped it (run.rs in
// crates/hrdr-tools/src/tools/shell) — and writes it only for a command that
// failed, after its output and before its own notes. So the marker is read only
// for a failed call, anywhere in the result rather than only in the last few
// lines.

import { argString, parseArgs, splitLines } from "./args.js";
import { shellDescription } from "../presentation.js";

const EXIT_RE = /^\[exit status: (\d+)\]$/;
// `{s}` is `ExitStatus`'s own Display, which on Unix reads
// `signal: 9 (SIGKILL)` — the marker already says it is a signal.
const SIGNAL_RE = /^\[killed by signal: (?:signal: )?(.+)\]$/;

/**
 * How a shell call ended: `{ code, signal }`, each null when unstated. A
 * successful call writes no marker, so its output is never read as one; a failed
 * call's marker comes after the command's output, so the last marker line wins.
 */
function shellEnding(result, failed) {
  if (!failed) {
    return { code: null, signal: "" };
  }
  const lines = splitLines(result);
  for (let i = lines.length - 1; i >= 0; i -= 1) {
    const line = lines[i];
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
  const ending = shellEnding(output, item?.status === "err");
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
