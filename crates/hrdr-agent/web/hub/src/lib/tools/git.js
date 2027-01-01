// The hub's `git` card: its subcommand, `status --short` groups, `log` rows and
// a `diff` patch, with the tool's plain output as the fallback.
//
// The `git` tool takes its flags as an array (`ToolBody` headline in
// crates/hrdr-agent/src/transcript.rs joins them after the subcommand), and its
// result is git's own stdout.

import { argStringList, parseArgs, splitLines } from "./args.js";
import { diffFromText } from "./diff.js";

const STATUS_RE = /^(.)(.) (.*)$/;
const LOG_COMMIT_RE = /^commit ([0-9a-f]{7,40})\b/;
const LOG_ONELINE_RE = /^([0-9a-f]{7,40}) (.*)$/;

/** The `git` detail: which subcommand ran, and how its output is read. */
export function gitView(item) {
  const parsed = parseArgs(item?.args) ?? {};
  const args = argStringList(parsed, "args");
  const subcommand = args[0] || "";
  const result = typeof item?.result === "string" ? item.result : "";
  const lines = splitLines(result);
  const isDiff = args.some(
    (arg) => arg === "diff" || arg === "show" || arg === "patch",
  );
  return {
    subcommand,
    command: ["git", ...args].join(" "),
    status:
      subcommand === "status" &&
      asksForShortStatus(args) &&
      item?.status !== "err"
        ? statusGroups(lines)
        : null,
    commits: subcommand === "log" ? logRows(lines) : [],
    diff: isDiff ? diffFromText(result) : null,
    output: result,
    lines,
  };
}

// Whether the call asked for the two-column short status. Plain `git status`
// prints prose and `--branch` adds a `## main...origin/main` header, neither of
// which is a change row.
function asksForShortStatus(args) {
  return args.some(
    (arg) =>
      arg === "--short" ||
      arg === "-s" ||
      arg === "--porcelain" ||
      arg.startsWith("--porcelain="),
  );
}

/**
 * `git status --short` output as staged, unstaged and untracked rows: the first
 * column is the index and the second the working tree, so `M ` is a staged
 * change and ` M` an unstaged one. A `##` branch header and any other line that
 * is not a change row land in `other`.
 */
export function statusGroups(lines) {
  const staged = [];
  const unstaged = [];
  const untracked = [];
  const other = [];
  for (const line of lines) {
    if (line.startsWith("##")) {
      other.push(line);
      continue;
    }
    const match = STATUS_RE.exec(line);
    if (!match) {
      if (line.trim()) {
        other.push(line);
      }
      continue;
    }
    const [index, work, path] = [match[1], match[2], match[3]];
    if (index === "?" && work === "?") {
      untracked.push({ code: "??", path });
      continue;
    }
    if (index !== " " && index !== "!") {
      staged.push({ code: index, path });
    }
    if (work !== " " && work !== "!") {
      unstaged.push({ code: work, path });
    }
  }
  return { staged, unstaged, untracked, other };
}

/**
 * `git log` output as commit rows: the default format (`commit <sha>`,
 * `Author:`, `Date:` and an indented message) or `--oneline`.
 */
export function logRows(lines) {
  const rows = [];
  let current = null;
  for (const line of lines) {
    const commit = LOG_COMMIT_RE.exec(line);
    if (commit) {
      current = { sha: commit[1], author: "", date: "", subject: "" };
      rows.push(current);
      continue;
    }
    const oneline = LOG_ONELINE_RE.exec(line);
    if (oneline && !current?.sha) {
      rows.push({ sha: oneline[1], author: "", date: "", subject: oneline[2] });
      current = null;
      continue;
    }
    if (!current) {
      continue;
    }
    if (line.startsWith("Author:")) {
      current.author = line.slice("Author:".length).trim();
      continue;
    }
    if (line.startsWith("Date:")) {
      current.date = line.slice("Date:".length).trim();
      continue;
    }
    if (line.startsWith("    ") && !current.subject) {
      current.subject = line.trim();
    }
  }
  return rows;
}
