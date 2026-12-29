// Pure tool-card presentation helpers for the hub PWA transcript.

import { sanitizeDisplayLabel, shellDescription } from './presentation.js';

// Keep in sync with TOOL_PATH_ARG_KEYS in
// crates/hrdr-agent/src/transcript.rs.
const PATH_ARG_KEYS = [
  'file_path',
  'filepath',
  'file',
  'filename',
  'file_name',
  'path_to_file',
];
const ERROR_TAIL_MAX_LINES = 3;

function parseArgs(raw) {
  if (raw === null || raw === undefined) {
    return null;
  }
  try {
    const parsed = JSON.parse(String(raw));
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed)
      ? parsed
      : null;
  } catch {
    return null;
  }
}

function argString(parsed, key) {
  const value = parsed[key];
  return typeof value === 'string' ? value : '';
}

function pathArg(parsed, name) {
  const direct = argString(parsed, 'path');
  if (direct.trim()) {
    return direct;
  }
  if (name === 'read' || name === 'write' || name === 'edit') {
    for (const key of PATH_ARG_KEYS) {
      const value = argString(parsed, key);
      if (value.trim()) {
        return value;
      }
    }
  }
  return '';
}

function pathLabel(parsed, name, fallback) {
  let label = pathArg(parsed, name);
  if (
    !label &&
    (name === 'read' ||
      name === 'write' ||
      name === 'edit' ||
      name === 'replace')
  ) {
    label = sanitizeDisplayLabel(argString(parsed, 'title'));
  }
  return sanitizeDisplayLabel(label || fallback);
}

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

// Shell `ToolOutput` deltas stream the full output, while `ToolEnd.result` is
// head-truncated, wrapped or replaced with an error line, so the card prefers
// the streamed output once it exists and falls back to the result otherwise.
export function shellOutputText(item) {
  if (!item || item.name !== 'shell') {
    return null;
  }
  if (typeof item.output === 'string' && item.output.length > 0) {
    return item.output;
  }
  return item.result || null;
}

function toolBodyText(item) {
  if (item?.name === 'shell') {
    if (typeof item.output === 'string' && item.output.length > 0) {
      return item.output;
    }
    if (item?.result) {
      return String(item.result);
    }
    return '';
  }
  if (item?.result) {
    return String(item.result);
  }
  if (item?.output !== null && item?.output !== undefined) {
    return String(item.output);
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

export function classifyDiffLine(line) {
  if (line.startsWith('+++')) {
    return 'file-add';
  }
  if (line.startsWith('---')) {
    return 'file-remove';
  }
  if (line.startsWith('@@')) {
    return 'hunk';
  }
  if (line.startsWith('+')) {
    return 'add';
  }
  if (line.startsWith('-')) {
    return 'remove';
  }
  return 'context';
}

function hasUnifiedDiff(lines) {
  return (
    lines.some((line) => line.startsWith('@@')) ||
    (lines.some((line) => line.startsWith('--- ')) &&
      lines.some((line) => line.startsWith('+++ ')))
  );
}

function splitLines(text) {
  const lines = String(text).replace(/\r\n?/g, '\n').split('\n');
  if (lines.length > 0 && lines[lines.length - 1] === '') {
    lines.pop();
  }
  return lines;
}

function argDiffLines(parsed) {
  const oldText =
    typeof parsed.old_string === 'string'
      ? parsed.old_string
      : typeof parsed.old === 'string'
        ? parsed.old
        : null;
  const newText =
    typeof parsed.new_string === 'string'
      ? parsed.new_string
      : typeof parsed.new === 'string'
        ? parsed.new
        : null;
  if (oldText === null && newText === null) {
    return null;
  }
  const lines = [];
  for (const line of oldText === null ? [] : splitLines(oldText)) {
    lines.push({ kind: 'remove', text: '-' + line });
  }
  for (const line of newText === null ? [] : splitLines(newText)) {
    lines.push({ kind: 'add', text: '+' + line });
  }
  return lines.length > 0 ? lines : null;
}

// A coloured diff for `edit`/`replace`: the unified diff in the result, or the
// old/new strings from the args while the call is still running or when the
// result is absent. A failed call's error text is never rendered as a diff.
export function toolDiffLines(item) {
  const name = item?.name || '';
  if (name !== 'edit' && name !== 'replace') {
    return null;
  }
  if (item.status === 'err') {
    return null;
  }
  const body = toolBodyText(item);
  if (body) {
    const lines = splitLines(body);
    if (hasUnifiedDiff(lines)) {
      return lines.map((line) => ({
        kind: classifyDiffLine(line),
        text: line,
      }));
    }
  }
  const parsed = parseArgs(item.args);
  return parsed ? argDiffLines(parsed) : null;
}
