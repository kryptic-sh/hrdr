import { describe, expect, it } from 'vitest';
import {
  argsDiffLines,
  classifyDiffLine,
  editDiff,
} from '../src/lib/tools/diff.js';

describe('classifyDiffLine', () => {
  it('classifies a unified diff line by its own prefix', () => {
    expect(classifyDiffLine('+++ b/x.rs')).toBe('file-add');
    expect(classifyDiffLine('--- a/x.rs')).toBe('file-remove');
    expect(classifyDiffLine('@@ -1,2 +1,3 @@')).toBe('hunk');
    // The shared classify_diff_line treats any leading `@` as a hunk.
    expect(classifyDiffLine('@decorator')).toBe('hunk');
    expect(classifyDiffLine('+added')).toBe('add');
    expect(classifyDiffLine('-removed')).toBe('remove');
    expect(classifyDiffLine(' context')).toBe('context');
  });
});

describe('editDiff', () => {
  it('reads the diff out of the result, or the old/new args while running', () => {
    const fromResult = editDiff({
      name: 'edit',
      status: 'ok',
      args: '{"path":"x.rs"}',
      result:
        '--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-old\n+new\n context\n',
    });
    expect(fromResult.lines.map((line) => line.kind)).toEqual([
      'file-remove',
      'file-add',
      'hunk',
      'remove',
      'add',
      'context',
    ]);
    expect(fromResult.lines[4].text).toBe('+new');
    expect(fromResult.additions).toBe(1);
    expect(fromResult.removals).toBe(1);

    const fromArgs = editDiff({
      name: 'edit',
      status: 'running',
      args: JSON.stringify({
        path: 'x.rs',
        old_string: 'old\nline',
        new_string: 'new\nline',
      }),
      result: '',
    });
    expect(fromArgs.lines).toEqual([
      { kind: 'remove', text: '-old' },
      { kind: 'remove', text: '-line' },
      { kind: 'add', text: '+new' },
      { kind: 'add', text: '+line' },
    ]);
    expect(fromArgs.additions).toBe(2);
    expect(fromArgs.removals).toBe(2);

    const replaceDiff = editDiff({
      name: 'replace',
      status: 'ok',
      result: '--- a/y\n+++ b/y\n@@ -1 +1 @@\n-a\n+b\n',
    });
    expect(replaceDiff.lines.some((line) => line.text === '+b')).toBe(true);

    // A failed call's error text is never rendered as a diff.
    expect(
      editDiff({
        name: 'edit',
        status: 'err',
        args: '{"old_string":"old","new_string":"new"}',
        result: 'failed',
      }),
    ).toBeNull();
    expect(
      editDiff({
        name: 'edit',
        status: 'err',
        args: '{"old_string":"old","new_string":"new"}',
        result: '@@ -1 +1 @@\n-old\n+new\n',
      }),
    ).toBeNull();
  });

  it('reads the replace [<rel>] [lsp] note as its diagnostics block', () => {
    const result = [
      'Replaced 2 occurrences across 1 file:',
      'src/a.rs',
      '[src/a.rs] [lsp] 1 error in src/a.rs:',
      '  src/a.rs:2:1 found boom',
      '',
      '--- a/src/a.rs',
      '+++ b/src/a.rs',
      '@@ -1 +1 @@',
      '-foo',
      '+bar',
    ].join('\n');
    const detail = editDiff({ name: 'replace', status: 'ok', result });
    expect(detail.diagnostics).toEqual([
      '[src/a.rs] [lsp] 1 error in src/a.rs:',
      '  src/a.rs:2:1 found boom',
    ]);
    expect(detail.lines.map((line) => line.kind)).toEqual([
      'file-remove',
      'file-add',
      'hunk',
      'remove',
      'add',
    ]);
    expect(detail.summary).toBe('Replaced 2 occurrences across 1 file:\nsrc/a.rs');
  });
});

describe('argsDiffLines', () => {
  it('keeps the constructed kinds rather than reclassifying the prefixed text', () => {
    // A removed line that itself starts with `-- ` and an added `++` line would
    // both be misread by the prefix classifier: those are raw unified-diff
    // headers, not content.
    const detail = argsDiffLines({
      old_string: '-- keep me\nplain',
      new_string: '++ add me',
    });
    expect(detail.lines).toEqual([
      { kind: 'remove', text: '--- keep me' },
      { kind: 'remove', text: '-plain' },
      { kind: 'add', text: '+++ add me' },
    ]);
    expect(detail.additions).toBe(1);
    expect(detail.removals).toBe(2);
  });

  it('returns null when neither old nor new text is present', () => {
    expect(argsDiffLines({})).toBeNull();
    expect(argsDiffLines({ old_string: '' })).toBeNull();
    expect(argsDiffLines({ old_string: 'a', new_string: '' })).toEqual({
      lines: [{ kind: 'remove', text: '-a' }],
      additions: 0,
      removals: 1,
      diagnostics: [],
      summary: '',
    });
  });
});
