import { describe, expect, it } from 'vitest';
import {
  classifyDiffLine,
  shellOutputText,
  toolDiffLines,
  toolErrorTail,
  toolHeadline,
} from '../src/lib/tool-display.js';

describe('toolHeadline', () => {
  it('summarizes built-in tools with their human-readable target', () => {
    expect(toolHeadline('read', JSON.stringify({ path: 'src/app.rs' }))).toBe(
      'src/app.rs'
    );
    expect(
      toolHeadline(
        'read',
        JSON.stringify({ file_path: 'x.rs', offset: 10, limit: 5 })
      )
    ).toBe('x.rs  (offset: 10, limit: 5)');
    expect(toolHeadline('edit', JSON.stringify({ path: 'a.rs' }))).toBe('a.rs');
    expect(toolHeadline('write', JSON.stringify({ file: 'b.rs' }))).toBe(
      'b.rs'
    );
    expect(toolHeadline('replace', JSON.stringify({ path: 'c.rs' }))).toBe(
      'c.rs'
    );
    expect(
      toolHeadline(
        'replace',
        JSON.stringify({ pattern: 'foo', replace: 'bar' })
      )
    ).toBe('foo');
    expect(
      toolHeadline(
        'replace',
        JSON.stringify({
          pattern: 'foo',
          replace: 'bar',
          path: 'src',
          glob: '*.rs',
        })
      )
    ).toBe('foo  in src  (*.rs)');
    expect(
      toolHeadline(
        'grep',
        JSON.stringify({ pattern: 'needle', path: 'src', glob: '*.rs' })
      )
    ).toBe('needle  in src  (*.rs)');
    expect(toolHeadline('find', JSON.stringify({ pattern: '*.toml' }))).toBe(
      '*.toml'
    );
    expect(toolHeadline('ls', '{"path":"crates"}')).toBe('crates');
    expect(toolHeadline('tree', '{}')).toBe('.');
  });

  it('uses a shell description, falling back to its command', () => {
    expect(
      toolHeadline(
        'shell',
        JSON.stringify({
          command: 'cargo test',
          description: 'run tests\u001b[2J\nsecond',
        })
      )
    ).toBe('run tests[2J');
    expect(
      toolHeadline(
        'shell',
        JSON.stringify({ command: 'cargo test', description: '   ' })
      )
    ).toBe('cargo test');
    expect(toolHeadline('shell', JSON.stringify({ command: 'echo hi' }))).toBe(
      'echo hi'
    );
  });

  it('never dumps raw JSON and leaves todo tools without a headline', () => {
    expect(toolHeadline('read', 'not-json')).toBe('');
    expect(toolHeadline('todo_list', '{"status":"pending"}')).toBe('');
    expect(
      toolHeadline('git', JSON.stringify({ args: ['status', '--short'] }))
    ).toBe('status --short');
    expect(toolHeadline('mcp__x', JSON.stringify({ query: 'find this' }))).toBe(
      'find this'
    );
  });

  it('falls back to the title when a path or pattern is missing', () => {
    for (const name of ['read', 'write', 'edit', 'replace']) {
      expect(
        toolHeadline(name, JSON.stringify({ title: 'Update manifest' }))
      ).toBe('Update manifest');
      expect(
        toolHeadline(
          name,
          JSON.stringify({ path: '', title: 'Update manifest' })
        )
      ).toBe('Update manifest');
    }
    expect(
      toolHeadline(
        'read',
        JSON.stringify({ title: 'Read Cargo.toml', offset: 10, limit: 5 })
      )
    ).toBe('Read Cargo.toml  (offset: 10, limit: 5)');
    for (const name of ['grep', 'find']) {
      expect(
        toolHeadline(name, JSON.stringify({ title: 'Find handlers' }))
      ).toBe('Find handlers');
      expect(
        toolHeadline(
          name,
          JSON.stringify({ title: 'Find handlers', glob: '*.rs' })
        )
      ).toBe('Find handlers  (*.rs)');
    }
    expect(
      toolHeadline('read', JSON.stringify({ path: '  ', file_path: 'real.rs' }))
    ).toBe('real.rs');
    expect(
      toolHeadline('read', JSON.stringify({ path: 'x.rs', title: 'Ignored' }))
    ).toBe('x.rs');
    expect(
      toolHeadline(
        'grep',
        JSON.stringify({ pattern: 'needle', title: 'Ignored' })
      )
    ).toBe('needle');
  });

  it('sanitizes an ANSI or control-char title used as headline fallback', () => {
    for (const name of ['read', 'write', 'edit', 'replace']) {
      expect(
        toolHeadline(name, JSON.stringify({ title: 'Read\u001b[2J\nsecond' }))
      ).toBe('Read[2J');
      expect(
        toolHeadline(name, JSON.stringify({ title: '\u001b\nsecond' }))
      ).toBe('?');
    }
    for (const name of ['grep', 'find']) {
      expect(
        toolHeadline(name, JSON.stringify({ title: 'Find\u001b[2J\nsecond' }))
      ).toBe('Find[2J');
      expect(
        toolHeadline(name, JSON.stringify({ title: '\u001b\nsecond' }))
      ).toBe('');
    }
  });

  it('shows the ACP title for a fallback tool without a native shape', () => {
    const args = JSON.stringify({
      title: 'Custom ACP action',
      locations: 'src/app.rs:7',
    });
    expect(toolHeadline('custom_kind', args)).toBe('Custom ACP action');
    expect(
      toolHeadline('mcp__x', JSON.stringify({ title: 'Custom tool' }))
    ).toBe('Custom tool');
  });
});

describe('tool output presentation helpers', () => {
  it('shows one shell output, preferring the streamed output', () => {
    expect(
      shellOutputText({ name: 'shell', output: 'live', result: 'final' })
    ).toBe('live');
    expect(
      shellOutputText({ name: 'shell', output: '', result: 'final' })
    ).toBe('final');
    expect(
      shellOutputText({ name: 'shell', output: null, result: 'final' })
    ).toBe('final');
    expect(
      shellOutputText({ name: 'shell', output: null, result: null })
    ).toBeNull();
    expect(shellOutputText({ name: 'read', output: 'x', result: 'y' })).toBe(
      null
    );
  });

  it('keeps the last three lines of a failed call', () => {
    expect(
      toolErrorTail({
        status: 'err',
        result: 'one\ntwo\nthree\nfour\n\n',
      })
    ).toBe('two\nthree\nfour');
    expect(
      toolErrorTail({
        name: 'shell',
        status: 'err',
        output: 'one\ntwo\nthree\nfour\n',
        result: 'Error: truncated',
      })
    ).toBe('two\nthree\nfour');
    expect(
      toolErrorTail({
        name: 'read',
        status: 'err',
        output: 'live',
        result: 'head\nmid\ntail',
      })
    ).toBe('head\nmid\ntail');
    expect(toolErrorTail({ status: 'ok', result: 'nope' })).toBe('');
    expect(toolErrorTail({ status: 'running', output: 'nope' })).toBe('');
  });

  it('classifies unified diff lines for colouring', () => {
    expect(classifyDiffLine('+++ b/x.rs')).toBe('file-add');
    expect(classifyDiffLine('--- a/x.rs')).toBe('file-remove');
    expect(classifyDiffLine('@@ -1,2 +1,3 @@')).toBe('hunk');
    expect(classifyDiffLine('@decorator')).toBe('context');
    expect(classifyDiffLine('+added')).toBe('add');
    expect(classifyDiffLine('-removed')).toBe('remove');
    expect(classifyDiffLine(' context')).toBe('context');
  });

  it('renders edit/replace diffs from result lines or old/new args', () => {
    const fromResult = toolDiffLines({
      name: 'edit',
      status: 'ok',
      args: '{"path":"x.rs"}',
      result: '--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-old\n+new\n context\n',
    });
    expect(fromResult.map((line) => line.kind)).toEqual([
      'file-remove',
      'file-add',
      'hunk',
      'remove',
      'add',
      'context',
    ]);
    expect(fromResult[4].text).toBe('+new');

    const fromArgs = toolDiffLines({
      name: 'edit',
      status: 'running',
      args: JSON.stringify({
        path: 'x.rs',
        old_string: 'old\nline',
        new_string: 'new\nline',
      }),
      result: null,
    });
    expect(fromArgs).toEqual([
      { kind: 'remove', text: '-old' },
      { kind: 'remove', text: '-line' },
      { kind: 'add', text: '+new' },
      { kind: 'add', text: '+line' },
    ]);

    const replaceDiff = toolDiffLines({
      name: 'replace',
      status: 'ok',
      result: '--- a/y\n+++ b/y\n@@ -1 +1 @@\n-a\n+b\n',
    });
    expect(replaceDiff.some((line) => line.text === '+b')).toBe(true);

    expect(
      toolDiffLines({
        name: 'edit',
        status: 'err',
        args: '{"old_string":"old","new_string":"new"}',
        result: 'failed',
      })
    ).toBeNull();
    expect(
      toolDiffLines({
        name: 'edit',
        status: 'err',
        args: '{"old_string":"old","new_string":"new"}',
        result: '@@ -1 +1 @@\n-old\n+new\n',
      })
    ).toBeNull();
    expect(
      toolDiffLines({ name: 'read', status: 'ok', result: 'plain' })
    ).toBeNull();
  });
});
