// The hub's `shell` card: the command, its live output and how it ended.
//
// The shell tool's result carries a trailing `[exit status: N]` marker when the
// command failed (`run.rs` in crates/hrdr-tools/src/tools/shell), which is the
// only place the exit code survives the tool's own `ok` answer.

import { argString, parseArgs, splitLines } from "./args.js";
import { shellDescription } from "../presentation.js";

const EXIT_RE = /\[exit status: (\d+)\]/;
const EXIT_LINE_MAX = 12;

/** The exit code a shell result states, or `null` when it states none. */
export function shellExitCode(result) {
  const lines = splitLines(result).slice(-EXIT_LINE_MAX);
  for (let i = lines.length - 1; i >= 0; i -= 1) {
    const match = EXIT_RE.exec(lines[i]);
    if (match) {
      return Number(match[1]);
    }
  }
  return null;
}

/** The `shell` detail: the command, its description and its output. */
export function shellView(item) {
  const raw = item?.args;
  const parsed = parseArgs(raw);
  // A call whose args are the command line itself (an ACP client's shape, or a
  // bare string) reads that string as the command.
  const command = parsed ? argString(parsed, "command") : String(raw ?? "").trim();
  const description = shellDescription(item?.args);
  const output = typeof item?.result === "string" ? item.result : "";
  const exitCode = shellExitCode(output);
  return {
    command,
    description,
    output,
    lines: splitLines(output),
    exitCode,
    running: item?.status === "running",
  };
}
