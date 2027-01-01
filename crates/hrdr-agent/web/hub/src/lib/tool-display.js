// Pure tool-card presentation helpers for the hub PWA transcript.
//
// The per-tool view models live beside this module in `lib/tools/`; what stays
// here is the headline, the error tail and the diff lines every card shares.

import { sanitizeDisplayLabel, shellDescription } from "./presentation.js";
import { argString, parseArgs, pathArg, pathLabel } from "./tools/args.js";
import { classifyDiffLine, editDiff } from "./tools/diff.js";

export { classifyDiffLine };

const ERROR_TAIL_MAX_LINES = 3;

function readSummary(parsed, name) {
  let summary = pathLabel(parsed, name, '?');
  const parts = [];
  if (typeof parsed.offset === 'number' && parsed.offset > 1) {
    parts.push('offset: ' + parsed.offset);
  }
  if (typeof parsed.limit === 'number') {
    parts.push('limit: ' + parsed.limit);
  }
  if (parts.length > 0) {
    summary += '  (' + parts.join(', ') + ')';
  }
  return summary;
}

// A concise one-line target for a tool call, adapting the shared Rust
// `tool_display` headlines for the PWA with extra fallbacks (shell command,
// unknown tool arg keys) rather than claiming exact parity.
export function toolHeadline(name, args) {
  const toolName = String(name || '');
  const parsed = parseArgs(args);
  if (!parsed) {
    return '';
  }
  if (toolName === 'shell') {
    const description = shellDescription(args);
    if (description) {
      return description;
    }
    return sanitizeDisplayLabel(argString(parsed, 'command'));
  }
  switch (toolName) {
    case 'write':
    case 'edit':
      return pathLabel(parsed, toolName, '?');
    case 'replace': {
      const pattern = sanitizeDisplayLabel(argString(parsed, 'pattern'));
      if (!pattern) {
        return pathLabel(parsed, toolName, '?');
      }
      let summary = pattern;
      if (pathArg(parsed, toolName)) {
        summary += '  in ' + pathLabel(parsed, toolName, '.');
      }
      const glob = argString(parsed, 'glob');
      if (glob) {
        summary += '  (' + sanitizeDisplayLabel(glob) + ')';
      }
      return summary.trim();
    }
    case 'read':
      return readSummary(parsed, toolName);
    case 'grep':
    case 'find': {
      let summary = sanitizeDisplayLabel(argString(parsed, 'pattern'));
      const hasPath = Boolean(pathArg(parsed, toolName));
      if (!summary && !hasPath) {
        summary = sanitizeDisplayLabel(argString(parsed, 'title'));
      }
      if (hasPath) {
        summary += '  in ' + pathLabel(parsed, toolName, '.');
      }
      const glob = argString(parsed, 'glob');
      if (glob) {
        summary += '  (' + sanitizeDisplayLabel(glob) + ')';
      }
      return summary.trim();
    }
    case 'ls':
    case 'tree':
      return pathLabel(parsed, toolName, '.');
    case 'todo_list':
    case 'todo_create':
    case 'todo_update':
      return '';
    case 'git': {
      const parts = Array.isArray(parsed.args)
        ? parsed.args.filter((part) => typeof part === 'string')
        : [];
      return sanitizeDisplayLabel(parts.join(' '));
    }
    default: {
      for (const key of [
        'description',
        'title',
        'command',
        'path',
        'pattern',
        'query',
      ]) {
        const value = argString(parsed, key);
        if (value) {
          return sanitizeDisplayLabel(value);
        }
      }
      return '';
    }
  }
}

function toolBodyText(item) {
  if (item?.result) {
    return String(item.result);
  }
  return '';
}

export function toolErrorTail(item) {
  if (!item || item.status !== 'err') {
    return '';
  }
  const lines = toolBodyText(item)
    .replace(/\r\n?/g, '\n')
    .replace(/\n+$/, '')
    .split('\n');
  return lines.slice(-ERROR_TAIL_MAX_LINES).join('\n');
}

// A coloured diff for `edit`/`replace`: the unified diff in the result, or the
// old/new strings from the args while the call is still running or when the
// result is absent. A failed call's error text is never rendered as a diff.
export function toolDiffLines(item) {
  const name = item?.name || '';
  if (name !== 'edit' && name !== 'replace') {
    return null;
  }
  return editDiff(item)?.lines ?? null;
}

