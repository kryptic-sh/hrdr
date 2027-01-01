// Tool-argument helpers shared by the hub's per-tool renderers.
//
// The shared transcript core hands the page a tool entry as
// `{ name, args, result, done, ok }` (`EntryKind::Tool` in
// `crates/hrdr-transcript`): `args` and `result` are the model's raw strings,
// so every renderer reads the same JSON keys through this one module.

import { sanitizeDisplayLabel } from "../presentation.js";

// Keep in sync with TOOL_PATH_ARG_KEYS in
// crates/hrdr-agent/src/transcript.rs.
export const PATH_ARG_KEYS = [
  "file_path",
  "filepath",
  "file",
  "filename",
  "file_name",
  "path_to_file",
];

/** A parsed tool-args object, or `null` when the raw args are not one. */
export function parseArgs(raw) {
  if (raw === null || raw === undefined) {
    return null;
  }
  try {
    const parsed = JSON.parse(String(raw));
    return parsed && typeof parsed === "object" && !Array.isArray(parsed)
      ? parsed
      : null;
  } catch {
    return null;
  }
}

/** A string field of parsed args, or `""`. */
export function argString(parsed, key) {
  const value = parsed?.[key];
  return typeof value === "string" ? value : "";
}

/** The `path`-style argument of a file tool, or `""`. */
export function pathArg(parsed, name) {
  if (!parsed) {
    return "";
  }
  const direct = argString(parsed, "path");
  if (direct.trim()) {
    return direct;
  }
  if (name === "read" || name === "write" || name === "edit") {
    for (const key of PATH_ARG_KEYS) {
      const value = argString(parsed, key);
      if (value.trim()) {
        return value;
      }
    }
  }
  return "";
}

/** The sanitized one-line path label of a file tool, or `fallback`. */
export function pathLabel(parsed, name, fallback) {
  let label = pathArg(parsed, name);
  if (
    !label &&
    (name === "read" ||
      name === "write" ||
      name === "edit" ||
      name === "replace")
  ) {
    label = sanitizeDisplayLabel(argString(parsed, "title"));
  }
  return sanitizeDisplayLabel(label || fallback);
}

/** A string-array argument (`git`'s `args`), or `[]`. */
export function argStringList(parsed, key) {
  const value = parsed?.[key];
  return Array.isArray(value)
    ? value.filter((part) => typeof part === "string")
    : [];
}

/** `text` split into lines, with the trailing newline's empty line dropped. */
export function splitLines(text) {
  const lines = String(text ?? "")
    .replace(/\r\n?/g, "\n")
    .split("\n");
  if (lines.length > 0 && lines[lines.length - 1] === "") {
    lines.pop();
  }
  return lines;
}

/** One line of `text`, collapsed, bounded to `max` characters. */
export function clipText(text, max) {
  const flat = String(text ?? "")
    .replace(/\s+/g, " ")
    .trim();
  const chars = Array.from(flat);
  return chars.length <= max ? flat : chars.slice(0, max - 1).join("") + "…";
}

/** The shared one-line label sanitizer, for renderers that read raw text. */
export function sanitizeLabel(text) {
  return sanitizeDisplayLabel(text);
}

/**
 * `path`'s extension as a highlight grammar name, or `""`: `write` and `read`
 * highlight a file body by its language.
 */
export function langForPath(path) {
  const name = String(path ?? "");
  const at = name.lastIndexOf(".");
  if (at < 1 || at === name.length - 1) {
    return "";
  }
  const ext = name.slice(at + 1);
  return /^[A-Za-z0-9_+]{1,12}$/.test(ext) ? ext.toLowerCase() : "";
}
