// The hub's generic card: any tool without a card of its own — an MCP tool, a
// skill, one a later release adds — as `key`/`value` argument rows instead of
// raw JSON.

import { clipText, parseArgs } from "./args.js";

const ARG_ROW_MAX_CHARS = 200;

/**
 * The generic card's argument rows: one `key`/`value` pair per argument, the
 * value clipped to one line, so a large JSON argument never dumps raw. A
 * non-object argument (a bare string or array) comes back as one clipped `raw`
 * line instead of rows.
 */
export function genericArgs(item) {
  const raw = item?.args;
  if (raw === null || raw === undefined || String(raw).trim() === "") {
    return { rows: [], raw: "" };
  }
  const parsed = parseArgs(raw);
  if (!parsed) {
    return { rows: [], raw: clipText(String(raw), ARG_ROW_MAX_CHARS) };
  }
  const rows = Object.keys(parsed)
    .sort()
    .map((key) => ({
      key,
      value: clipText(plainValue(parsed[key]), ARG_ROW_MAX_CHARS),
    }));
  return { rows, raw: "" };
}

// One argument's value as a line of text: strings bare, anything else as JSON.
function plainValue(value) {
  if (typeof value === "string") {
    return value;
  }
  try {
    return JSON.stringify(value) ?? "";
  } catch {
    return String(value);
  }
}
