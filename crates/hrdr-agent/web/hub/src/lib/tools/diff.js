// Unified-diff parsing for the hub's diff cards (`edit`/`replace`, `git diff`).
//
// The TUI classifies and colours each line the same way
// (`diff_line_spans` in crates/hrdr-tui/src/ui/tool_render.rs), including the
// edit tool's `[lsp]` diagnostics block, which is not diff text at all.

import { parseArgs, splitLines } from "./args.js";

/**
 * The colour kind of one unified-diff line. A line is classified by its own
 * prefix, so `--- a/x` reads as a file header and not as a removal.
 */
export function classifyDiffLine(line) {
  if (line.startsWith("+++")) {
    return "file-add";
  }
  if (line.startsWith("---")) {
    return "file-remove";
  }
  if (line.startsWith("@@")) {
    return "hunk";
  }
  if (line.startsWith("+")) {
    return "add";
  }
  if (line.startsWith("-")) {
    return "remove";
  }
  return "context";
}

/** Whether `lines` hold a unified diff rather than plain output. */
export function hasUnifiedDiff(lines) {
  return (
    lines.some((line) => line.startsWith("@@")) ||
    (lines.some((line) => line.startsWith("--- ")) &&
      lines.some((line) => line.startsWith("+++ ")))
  );
}

/**
 * One text as coloured diff lines plus its `+N`/`-M` counts, or `null` when
 * the text holds no unified diff.
 */
export function diffFromText(text) {
  const lines = splitLines(text);
  if (lines.length === 0 || !hasUnifiedDiff(lines)) {
    return null;
  }
  return diffSummary(lines);
}

/** `lines` classified for rendering, with the added/removed line counts. */
export function diffSummary(lines) {
  const out = [];
  let additions = 0;
  let removals = 0;
  for (const line of lines) {
    const kind = classifyDiffLine(line);
    if (kind === "add") {
      additions += 1;
    } else if (kind === "remove") {
      removals += 1;
    }
    out.push({ kind, text: line });
  }
  return { lines: out, additions, removals };
}

/**
 * A diff split into its hunks and its `[lsp]` diagnostics block: the edit and
 * replace tools append the diagnostics after the patch, as a `[lsp]` header
 * followed by indented `path:line:col message` rows, and the block ends where
 * the diff resumes — a non-indented line that is not the header.
 */
export function splitLspDiagnostics(lines) {
  const diff = [];
  const diagnostics = [];
  let inLsp = false;
  for (const line of lines) {
    if (!line.startsWith(" ") && !line.startsWith("[lsp]")) {
      inLsp = false;
    }
    if (line.startsWith("[lsp]") || inLsp) {
      inLsp = true;
      diagnostics.push(line);
      continue;
    }
    diff.push(line);
  }
  return { diff, diagnostics };
}

/**
 * `edit`/`replace` detail: the unified diff in the result (its `[lsp]`
 * diagnostics pulled out beside it), or the old/new strings from the args
 * while the call is still running or when the result carries no diff. A
 * failed call's error text is never rendered as a diff.
 */
export function diffDetail(item) {
  if (item?.status === "err") {
    return null;
  }
  const result = typeof item?.result === "string" ? item.result : "";
  if (result.trim()) {
    const { diff, diagnostics } = splitLspDiagnostics(splitLines(result));
    const start = diff.findIndex(isDiffStart);
    if (start !== -1 && hasUnifiedDiff(diff.slice(start))) {
      return {
        ...diffSummary(diff.slice(start)),
        diagnostics,
        summary: diff.slice(0, start).join("\n").trim(),
      };
    }
  }
  return null;
}

// Whether `line` opens the patch itself rather than the tool's own preamble
// (`Replaced 1 occurrence(s) in …`, `git diff`'s `diff --git …`).
function isDiffStart(line) {
  return (
    line.startsWith("--- ") ||
    line.startsWith("+++ ") ||
    line.startsWith("@@") ||
    line.startsWith("diff --git")
  );
}

/** The diff an `edit`/`replace` card draws: the result's patch, else the args'. */
export function editDiff(item) {
  if (item?.status === "err") {
    return null;
  }
  const detail = diffDetail(item);
  if (detail) {
    return detail;
  }
  const parsed = parseArgs(item?.args);
  return parsed ? argsDiffLines(parsed) : null;
}

/** The old/new replacement args as diff lines, or `null` when absent. */
export function argsDiffLines(parsed) {
  const oldText =
    typeof parsed?.old_string === "string"
      ? parsed.old_string
      : typeof parsed?.old === "string"
        ? parsed.old
        : null;
  const newText =
    typeof parsed?.new_string === "string"
      ? parsed.new_string
      : typeof parsed?.new === "string"
        ? parsed.new
        : null;
  if (oldText === null && newText === null) {
    return null;
  }
  const lines = [];
  for (const line of oldText === null ? [] : splitLines(oldText)) {
    lines.push({ kind: "remove", text: "-" + line });
  }
  for (const line of newText === null ? [] : splitLines(newText)) {
    lines.push({ kind: "add", text: "+" + line });
  }
  if (lines.length === 0) {
    return null;
  }
  return {
    ...diffSummary(lines.map((line) => line.text)),
    diagnostics: [],
    summary: "",
  };
}
