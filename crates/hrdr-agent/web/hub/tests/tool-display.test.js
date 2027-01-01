import { describe, expect, it } from 'vitest';
import { toolErrorTail, toolHeadline } from '../src/lib/tool-display.js';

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
  it('keeps the last three lines of a failed call', () => {
    expect(
      toolErrorTail({
        status: 'err',
        result: 'one\ntwo\nthree\nfour\n\n',
      })
    ).toBe('two\nthree\nfour');
    expect(
      toolErrorTail({
        name: 'read',
        status: 'err',
        result: 'head\nmid\ntail',
      })
    ).toBe('head\nmid\ntail');
    expect(toolErrorTail({ status: 'ok', result: 'nope' })).toBe('');
    expect(toolErrorTail({ status: 'running', result: 'nope' })).toBe('');
  });
});
