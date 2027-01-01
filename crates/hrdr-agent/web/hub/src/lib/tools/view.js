// One tool call's hub view model: which card draws it, what its header says and
// which family detail the card body renders.
//
// Its input is the page's render item for a core tool entry — `{ name, args,
// result, status }` as `toolRenderFields` (src/lib/transcript-core-view.js)
// builds it from the core's `EntryKind::Tool`. Nothing in the core splits a call
// by tool, so the dispatch here is the one place the PWA decides that. Every
// family parser is a pure function beside this module, so each card's body
// renders only what it is handed.

import { sanitizeDisplayLabel } from "../presentation.js";
import { toolErrorTail, toolHeadline } from "../tool-display.js";
import { editDiff } from "./diff.js";
import { parseArgs } from "./args.js";
import { dirView, grepView } from "./search.js";
import { gitView } from "./git.js";
import { readView, writeView } from "./files.js";
import { shellView } from "./shell.js";
import { todoDiff } from "./todo-diff.js";
import { agentView } from "./agent.js";
import { genericArgs } from "./generic.js";
import { goalView } from "./goal.js";
import { memoryView } from "./memory.js";
import { fetchView, webSearchView } from "./web.js";

// The names the tools register under: `shell` (crates/hrdr-tools/src/tools/shell.rs),
// `fetch`/`search` (crates/hrdr-tools/src/web.rs), the todo/goal/memory families.
const SHELL_NAMES = ["shell"];
const TODO_NAMES = ["todo_list", "todo_create", "todo_update"];
const GOAL_NAMES = [
  "goal_set",
  "goal_show",
  "goal_pause",
  "goal_resume",
  "goal_clear",
];
const MEMORY_NAMES = [
  "memory_view",
  "memory_write",
  "memory_edit",
  "memory_delete",
  "memory_search",
];

const ICONS = {
  shell: "❯",
  read: "📄",
  write: "📝",
  edit: "✏️",
  replace: "🔁",
  grep: "🔍",
  find: "🔍",
  dir: "📁",
  git: "🌿",
  todo: "📋",
  goal: "🎯",
  agent: "🤖",
  fetch: "🔗",
  search: "🌐",
  memory: "🧠",
  ask: "❓",
  generic: "⚙",
};

/** The card family one tool name belongs to. */
export function toolFamily(name) {
  const tool = String(name || "");
  if (SHELL_NAMES.includes(tool)) {
    return "shell";
  }
  if (tool === "read" || tool === "write") {
    return tool;
  }
  if (tool === "edit" || tool === "replace") {
    return tool;
  }
  if (tool === "grep" || tool === "find") {
    return tool;
  }
  if (tool === "ls" || tool === "tree") {
    return "dir";
  }
  if (tool === "git") {
    return "git";
  }
  if (TODO_NAMES.includes(tool)) {
    return "todo";
  }
  if (GOAL_NAMES.includes(tool)) {
    return "goal";
  }
  if (tool === "agent") {
    return "agent";
  }
  if (tool === "fetch") {
    return "fetch";
  }
  if (tool === "search") {
    return "search";
  }
  if (MEMORY_NAMES.includes(tool)) {
    return "memory";
  }
  if (tool === "ask") {
    return "ask";
  }
  return "generic";
}

/**
 * The view model for one tool item: `{ family, icon, name, headline, chips,
 * detail, errorTail, copy, failure }`. `chips` are the compact meta the header
 * shows (`{ kind, text }`), `copy` is the text a copy button hands out, and
 * `failure` is the call's own error text when it failed — what a body draws
 * instead of an empty state parsed out of an error message.
 */
export function toolView(item) {
  const name = String(item?.name || "tool");
  const family = effectiveFamily(name, item);
  const detail = familyDetail(family, item);
  const headline = familyHeadline(family, name, item, detail);
  return {
    family,
    icon: ICONS[family] ?? ICONS.generic,
    name,
    headline,
    chips: familyChips(family, detail),
    detail,
    errorTail: toolErrorTail(item),
    copy: copyText(family, detail, headline),
    failure: item?.status === "err" ? String(item.result ?? "") : "",
  };
}

// A call whose args are a non-empty string that is not the JSON object its
// family reads — bare string args, an ACP title — falls back instead of
// drawing an empty card: `shell` reads the string as its command, and every
// other family hands the call to the generic card. A call with no args at all
// keeps its own family.
function effectiveFamily(name, item) {
  const family = toolFamily(name);
  const raw = item?.args;
  if (family === "shell" || raw === null || raw === undefined || String(raw).trim() === "") {
    return family;
  }
  return parseArgs(raw) ? family : "generic";
}

function familyDetail(family, item) {
  switch (family) {
    case "shell":
      return shellView(item);
    case "read":
      return readView(item);
    case "write":
      return writeView(item);
    case "edit":
    case "replace": {
      const parsed = parseArgs(item?.args) ?? {};
      const diff = editDiff(item);
      return {
        diff,
        pattern: typeof parsed.pattern === "string" ? parsed.pattern : "",
        replacement: typeof parsed.replace === "string" ? parsed.replace : "",
        glob: typeof parsed.glob === "string" ? parsed.glob : "",
        result: typeof item?.result === "string" ? item.result : "",
      };
    }
    case "grep":
    case "find":
      return grepView(item);
    case "dir":
      return dirView(item);
    case "git":
      return gitView(item);
    case "todo":
      return todoDiff(item);
    case "goal":
      return goalView(item);
    case "agent":
      return agentView(item);
    case "fetch":
      return fetchView(item);
    case "search":
      return webSearchView(item);
    case "memory":
      return memoryView(item);
    case "ask": {
      const parsed = parseArgs(item?.args) ?? {};
      return {
        question: typeof parsed.question === "string" ? parsed.question : "",
        options: Array.isArray(parsed.options)
          ? parsed.options.filter((option) => typeof option === "string")
          : [],
      };
    }
    default: {
      const args = genericArgs(item);
      return {
        rows: args.rows,
        raw: args.raw,
        output: typeof item?.result === "string" ? item.result : "",
      };
    }
  }
}

// The header's one-line target. Every family's own headline goes through the
// shared label sanitizer, the same one `toolHeadline` applies: one line, no
// control or invisible characters, bounded length.
function familyHeadline(family, name, item, detail) {
  switch (family) {
    case "goal":
      return sanitizeDisplayLabel(detail.content || detail.note || "");
    case "agent":
      return sanitizeDisplayLabel(detail.description || detail.profile || "");
    case "fetch":
      return sanitizeDisplayLabel(detail.url);
    case "search":
      return sanitizeDisplayLabel(detail.query);
    case "memory":
      return sanitizeDisplayLabel(
        detail.name || detail.query || detail.scope || "",
      );
    case "ask":
      return sanitizeDisplayLabel(detail.question);
    default:
      break;
  }
  return toolHeadline(name, item?.args);
}

function familyChips(family, detail) {
  switch (family) {
    case "shell": {
      const chips = [];
      if (Number.isInteger(detail.exitCode)) {
        chips.push({
          kind: detail.exitCode === 0 ? "meta" : "remove",
          text: "exit " + detail.exitCode,
        });
      } else if (detail.signal) {
        chips.push({ kind: "remove", text: "signal " + detail.signal });
      }
      if (detail.lines.length > 0) {
        chips.push({ kind: "meta", text: detail.lines.length + " lines" });
      }
      return chips;
    }
    case "read": {
      const chips = [];
      if (detail.range) {
        chips.push({ kind: "meta", text: detail.range });
      }
      if (detail.lineCount > 0) {
        chips.push({ kind: "meta", text: detail.lineCount + " lines" });
      }
      return chips;
    }
    case "write": {
      const chips = [];
      if (detail.badge) {
        chips.push({ kind: "add", text: detail.badge });
      }
      if (detail.lang) {
        chips.push({ kind: "meta", text: detail.lang });
      }
      if (detail.lineCount > 0) {
        chips.push({ kind: "meta", text: detail.lineCount + " lines" });
      }
      return chips;
    }
    case "edit":
    case "replace": {
      const chips = [];
      if (detail.diff) {
        chips.push({ kind: "add", text: "+" + detail.diff.additions });
        chips.push({ kind: "remove", text: "−" + detail.diff.removals });
      }
      if (detail.diff?.diagnostics?.length) {
        chips.push({
          kind: "remove",
          text: detail.diff.diagnostics.length + " lsp",
        });
      }
      return chips;
    }
    case "grep":
    case "find":
      return detail.count > 0
        ? [
            {
              kind: "meta",
              text:
                detail.count +
                (family === "find" ? " files" : detail.count === 1 ? " match" : " matches"),
            },
          ]
        : [];
    case "dir":
      return detail.entries > 0
        ? [{ kind: "meta", text: detail.entries + " entries" }]
        : [];
    case "git":
      return detail.command
        ? [{ kind: "meta", text: detail.command }]
        : [];
    case "todo": {
      const chips = [];
      if (detail.counts.added > 0) {
        chips.push({ kind: "add", text: "+" + detail.counts.added });
      }
      if (detail.counts.removed > 0) {
        chips.push({ kind: "remove", text: "−" + detail.counts.removed });
      }
      if (detail.counts.changed > 0) {
        chips.push({ kind: "meta", text: detail.counts.changed + " changed" });
      }
      return chips;
    }
    case "goal":
      return detail.state ? [{ kind: "meta", text: detail.state }] : [];
    case "agent": {
      const chips = [];
      if (detail.profile) {
        chips.push({ kind: "meta", text: detail.profile });
      }
      if (detail.model) {
        chips.push({ kind: "meta", text: detail.model });
      }
      return chips;
    }
    case "search":
      return detail.hits.length > 0
        ? [{ kind: "meta", text: detail.hits.length + " results" }]
        : [];
    case "fetch":
      return detail.host ? [{ kind: "meta", text: detail.host }] : [];
    case "memory": {
      const chips = [];
      if (detail.scope) {
        chips.push({ kind: "meta", text: detail.scope });
      }
      if (detail.memType) {
        chips.push({ kind: "meta", text: detail.memType });
      }
      return chips;
    }
    default:
      return [];
  }
}

// What a card's copy button hands out: a shell call's command, a file's text or
// contents, a diff's patch, a search's hits, the todo list, a generic tool's
// output.
function copyText(family, detail, headline) {
  switch (family) {
    case "shell":
      return detail.command || "";
    case "read":
      return detail.rows
        ? detail.rows.map((row) => row.text).join("\n")
        : detail.text;
    case "write":
      return detail.content;
    case "edit":
    case "replace":
      return detail.diff
        ? detail.diff.lines.map((line) => line.text).join("\n")
        : detail.result;
    case "todo":
      return detail.rows
        .map((row) => "#" + row.id + " [" + row.status + "] " + row.content)
        .join("\n");
    case "grep":
    case "find":
      return detail.groups.length > 0
        ? detail.groups
            .flatMap((group) =>
              group.rows.map(
                (row) => group.path + ":" + String(row.line) + ":" + row.text,
              ),
            )
            .join("\n")
        : detail.paths.join("\n");
    case "dir":
      return detail.rows.map((row) => row.name).join("\n");
    case "git":
      return detail.output;
    case "agent":
      return detail.result;
    case "fetch":
      return detail.text;
    case "search":
      return detail.hits
        .map((hit) => hit.index + ". " + hit.title + " " + hit.url)
        .join("\n");
    case "memory":
      return detail.body || detail.result;
    default:
      return detail.output || detail.raw || headline;
  }
}
