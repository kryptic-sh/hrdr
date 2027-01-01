// The hub's `memory_*` cards.
//
// The memory tools take a `scope`, a `name` (a slug), a `type` and a
// `description`/`body` (crates/hrdr-tools/src/memory.rs), and answer
// `saved <scope> memory '<slug>' (type: <type>)`, `updated …` or
// `deleted …`; `memory_view` and `memory_search` answer their own text.

import { argString, parseArgs } from "./args.js";

const MEMORY_SAVED_RE = /^(saved|updated|deleted) (\w+) memory '([^']+)'(?: \(type: (\w+)\))?/;

/** The `memory_*` card: the memory's name, scope, type and body or outcome. */
export function memoryView(item) {
  const name = item?.name || "";
  const parsed = parseArgs(item?.args) ?? {};
  const result = typeof item?.result === "string" ? item.result : "";
  const saved = MEMORY_SAVED_RE.exec(result.trim());
  return {
    tool: name,
    verb: saved ? saved[1] : "",
    scope: argString(parsed, "scope") || (saved ? saved[2] : ""),
    name: argString(parsed, "name") || (saved ? saved[3] : ""),
    memType: argString(parsed, "type") || (saved ? saved[4] || "" : ""),
    description: argString(parsed, "description"),
    query: argString(parsed, "query"),
    body: argString(parsed, "body"),
    result,
  };
}
