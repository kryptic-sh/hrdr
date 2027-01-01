import { fireEvent, render, screen } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import TranscriptItem from '../src/lib/TranscriptItem.svelte';
import { resetMarkdownState } from '../src/lib/markdown.js';
import { setCodeHighlighter } from '../src/lib/highlight.js';

let nextId = 0;

function renderTool(overrides) {
  nextId += 1;
  return render(TranscriptItem, {
    props: {
      item: {
        id: 'tool-' + String(nextId),
        type: 'tool',
        name: 'read',
        status: 'ok',
        args: '{"path":"src/app.rs"}',
        result: '',
        ...overrides,
      },
      onAskReply: vi.fn(),
    },
  });
}

function card(view) {
  return view.container.querySelector('.tool-card');
}

describe('per-tool hub cards', () => {
  beforeEach(() => {
    resetMarkdownState();
    setCodeHighlighter(null);
  });

  afterEach(() => {
    setCodeHighlighter(null);
  });

  it('draws a shell card with a terminal line, output and an exit chip', () => {
    const view = renderTool({
      name: 'shell',
      args: JSON.stringify({ command: 'cargo test', description: 'run tests' }),
      result: 'fail line\n[exit status: 101]',
      status: 'err',
    });
    expect(card(view).dataset.tool).toBe('shell');
    expect(card(view).querySelector('.tool-headline')).toHaveTextContent(
      'run tests',
    );
    expect(card(view).querySelector('.tool-terminal')).toHaveTextContent(
      '$ cargo test',
    );
    expect(card(view).querySelector('.tool-pre-error')).toHaveTextContent(
      '[exit status: 101]',
    );
    expect(
      Array.from(card(view).querySelectorAll('.tool-chip')).map(
        (chip) => chip.textContent,
      ),
    ).toEqual(['exit 101', '2 lines']);
    expect(card(view).querySelector('.tool-badge.err')).toHaveTextContent(
      'error',
    );
  });

  it('bounds a long shell output behind a show-more control', async () => {
    const lines = Array.from({ length: 40 }, (_, i) => 'line ' + String(i));
    const view = renderTool({
      name: 'shell',
      args: JSON.stringify({ command: 'seq 40' }),
      result: lines.join('\n'),
    });
    const pre = card(view).querySelector('.tool-pre');
    expect(pre.textContent.split('\n')).toHaveLength(24);
    const more = card(view).querySelector('.tool-more');
    expect(more).toHaveTextContent('Show 16 more lines');
    expect(more).toHaveAttribute('aria-expanded', 'false');
    await fireEvent.click(more);
    expect(card(view).querySelector('.tool-pre').textContent.split('\n')).toHaveLength(40);
    expect(card(view).querySelector('.tool-more')).toHaveTextContent('Show less');
  });

  it('numbers a read card’s lines and chips its range', () => {
    const view = renderTool({
      args: JSON.stringify({ path: 'src/app.rs', offset: 120, limit: 2 }),
      result: '   120: fn a() {}\n   121: fn b() {}\n',
    });
    expect(card(view).dataset.tool).toBe('read');
    const rows = Array.from(card(view).querySelectorAll('.code-line'));
    expect(rows.map((row) => row.querySelector('.code-no').textContent)).toEqual([
      '120',
      '121',
    ]);
    expect(rows[1].querySelector('.code-text')).toHaveTextContent('fn b() {}');
    expect(card(view).querySelector('.tool-chip')).toHaveTextContent('L120–L121');
  });

  it('highlights a write card’s code through the shared highlighter', () => {
    setCodeHighlighter(
      (lang, code) =>
        '{"plain":false,"lines":[[' +
        JSON.stringify({ fg: '#c0c5ce', text: code.split('\n')[0] + '\n' }) +
        ']]}',
    );
    const view = renderTool({
      name: 'write',
      args: JSON.stringify({ path: 'src/new.rs', content: 'fn a() {}' }),
      result: 'Created src/new.rs (1 lines)',
    });
    expect(card(view).dataset.tool).toBe('write');
    const spans = card(view).querySelectorAll('.code-text span.hl-c0c5ce');
    expect(spans).toHaveLength(1);
    expect(spans[0]).toHaveTextContent('fn a() {}');
    expect(card(view).querySelector('.tool-chip')).toHaveTextContent('created');
  });

  it('falls back to plain code when the highlighter answer does not match', () => {
    setCodeHighlighter(() => '{"plain":false,"lines":[[{"fg":"#c0c5ce","text":"other\\n"}]]}');
    const view = renderTool({
      name: 'write',
      args: JSON.stringify({ path: 'src/new.rs', content: 'fn a() {}' }),
      result: 'Created src/new.rs (1 lines)',
    });
    expect(card(view).querySelector('.code-text')).toHaveTextContent('fn a() {}');
    expect(card(view).querySelector('.hl-c0c5ce')).toBeNull();
  });

  it('draws an edit card with coloured lines, counts and the lsp panel', () => {
    const view = renderTool({
      name: 'edit',
      args: JSON.stringify({ path: 'a.rs', old_string: 'old', new_string: 'new' }),
      result: [
        'Replaced 1 occurrence(s) in a.rs',
        '--- a/a.rs',
        '+++ b/a.rs',
        '@@ -1 +1 @@',
        '-old',
        '+new',
        '[lsp] diagnostics:',
        '  src/a.rs:3:1 error: unused import',
      ].join('\n'),
    });
    expect(card(view).dataset.tool).toBe('edit');
    expect(card(view).querySelector('.tool-summary-text')).toHaveTextContent(
      'Replaced 1 occurrence(s) in a.rs',
    );
    expect(card(view).querySelector('.diff-add')).toHaveTextContent('+new');
    expect(card(view).querySelector('.diff-remove')).toHaveTextContent('-old');
    expect(card(view).querySelector('.tool-lsp-pre')).toHaveTextContent(
      'src/a.rs:3:1 error: unused import',
    );
    expect(card(view).querySelector('.tool-diff')).not.toHaveTextContent(
      '[lsp] diagnostics',
    );
  });

  it('groups grep matches by file and collapses a group on a tap', async () => {
    const view = renderTool({
      name: 'grep',
      args: JSON.stringify({ pattern: 'needle', path: 'src' }),
      result: 'src/a.rs:3:needle here\nsrc/a.rs:9:needle again\n',
    });
    expect(card(view).dataset.tool).toBe('grep');
    const group = card(view).querySelector('.match-file');
    expect(group).toHaveTextContent('src/a.rs');
    expect(group.querySelector('.match-count')).toHaveTextContent('2');
    expect(card(view).querySelectorAll('.match-row')).toHaveLength(2);
    await fireEvent.click(group);
    expect(card(view).querySelectorAll('.match-row')).toHaveLength(0);
    expect(group).toHaveAttribute('aria-expanded', 'false');
  });

  it('draws a tree card with indented rows and its root', () => {
    const view = renderTool({
      name: 'tree',
      args: JSON.stringify({ path: 'crates' }),
      result: 'crates/\n├── src/\n│   └── main.rs\n└── Cargo.toml\n',
    });
    expect(card(view).dataset.tool).toBe('dir');
    expect(card(view).querySelector('.dir-root')).toHaveTextContent('crates/');
    const rows = Array.from(card(view).querySelectorAll('.dir-row'));
    expect(rows).toHaveLength(3);
    expect(rows[1].getAttribute('style')).toContain('--depth: 1');
    expect(rows[1]).toHaveClass('dir-file');
  });

  it('draws a git status card in staged, unstaged and untracked groups', () => {
    const view = renderTool({
      name: 'git',
      args: JSON.stringify({ args: ['status', '--short'] }),
      result: 'M  a.rs\n M b.rs\n?? c.rs\n',
    });
    expect(card(view).dataset.tool).toBe('git');
    expect(card(view).querySelector('.git-staged .git-path')).toHaveTextContent(
      'a.rs',
    );
    expect(card(view).querySelector('.git-unstaged .git-path')).toHaveTextContent(
      'b.rs',
    );
    expect(
      card(view).querySelector('.git-untracked .git-path'),
    ).toHaveTextContent('c.rs');
  });

  it('draws a todo diff: new items green with NEW, cancelled struck through', () => {
    const view = renderTool({
      name: 'todo_update',
      args: JSON.stringify({
        updates: [
          { id: 2, status: 'cancelled' },
          { id: 3, status: 'completed', evidence: 'cargo test: 9 passed' },
        ],
      }),
      result:
        'Updated #2, #3.\n#1   open\n#2 ✗ dropped\n#3 ✓ shipped\n    ↳ cargo test: 9 passed\n',
    });
    expect(card(view).dataset.tool).toBe('todo');
    const rows = Array.from(card(view).querySelectorAll('.todo-row'));
    expect(rows.map((row) => row.className)).toEqual([
      'todo-row todo-unchanged',
      'todo-row todo-removed',
      'todo-row todo-changed',
    ]);
    expect(rows[1].querySelector('.todo-content')).toHaveTextContent('dropped');
    expect(rows[1].querySelector('.todo-mark')).toHaveTextContent('−');
    expect(rows[2].querySelector('.todo-changes')).toHaveTextContent(
      'status → completed',
    );
    expect(card(view).querySelector('.todo-evidence')).toHaveTextContent(
      '↳ cargo test: 9 passed',
    );
    expect(
      Array.from(card(view).querySelectorAll('.tool-chip')).map(
        (chip) => chip.textContent,
      ),
    ).toEqual(['−1', '1 changed']);
  });

  it('marks a todo_create call’s new items with a NEW badge', () => {
    const view = renderTool({
      name: 'todo_create',
      args: JSON.stringify({ items: [{ content: 'fresh work' }] }),
      result: 'Created #2.\n#1 ✓ done\n#2   fresh work\n',
    });
    const added = card(view).querySelector('.todo-added');
    expect(added.querySelector('.todo-content')).toHaveTextContent('fresh work');
    expect(added.querySelector('.todo-badge')).toHaveTextContent('NEW');
    expect(added.querySelector('.todo-mark')).toHaveTextContent('+');
  });

  it('draws a goal card with its state pill and the goal text', () => {
    const view = renderTool({
      name: 'goal_pause',
      args: '{}',
      result: 'goal paused: ship the release',
    });
    expect(card(view).dataset.tool).toBe('goal');
    expect(card(view).querySelector('.goal-text')).toHaveTextContent(
      'ship the release',
    );
    expect(card(view).querySelector('.tool-chip')).toHaveTextContent('paused');
  });

  it('links a fetched page with a safe URL and refuses a javascript: one', () => {
    const ok = renderTool({
      name: 'fetch',
      args: JSON.stringify({ url: 'https://example.com/docs' }),
      result:
        'URL: https://example.com/docs\n\n<untrusted-content-0a1b source="https://example.com/docs">\npage text\n</untrusted-content-0a1b>\nnote line\n',
    });
    const link = card(ok).querySelector('.web-link');
    expect(link).toHaveAttribute('href', 'https://example.com/docs');
    expect(link).toHaveAttribute('target', '_blank');
    expect(link).toHaveAttribute('rel', 'noopener noreferrer');
    expect(card(ok).querySelector('.tool-pre')).toHaveTextContent('page text');
    expect(card(ok)).not.toHaveTextContent('note line');

    const bad = renderTool({
      name: 'fetch',
      args: JSON.stringify({ url: 'javascript:alert(1)' }),
      result: 'URL: javascript:alert(1)\n\nbody',
    });
    expect(card(bad).querySelector('.web-link')).toBeNull();
    expect(card(bad).querySelector('a')).toBeNull();
    expect(card(bad).querySelector('.web-url')).toHaveTextContent(
      'javascript:alert(1)',
    );
  });

  it('refuses an unsafe search hit link and keeps the hit text plain', () => {
    const view = renderTool({
      name: 'search',
      args: JSON.stringify({ query: 'rust' }),
      result:
        'Search results for "rust":\n\n<untrusted-content-0a1b source="web search">\n\n1. Bad\n   javascript:alert(1)\n   snippet\n</untrusted-content-0a1b>\nnote\n',
    });
    expect(card(view).dataset.tool).toBe('search');
    expect(card(view).querySelector('.web-hit-title')).toHaveTextContent('Bad');
    expect(card(view).querySelector('.web-hit a')).toBeNull();
    expect(card(view).querySelector('.web-hit-snippet')).toHaveTextContent(
      'snippet',
    );
  });

  it('shows a generic tool’s args as key/value rows and never raw JSON', () => {
    const view = renderTool({
      name: 'mcp__github__list_issues',
      args: JSON.stringify({ state: 'open', per_page: 30 }),
      result: 'three issues',
    });
    expect(card(view).dataset.tool).toBe('generic');
    const rows = Array.from(card(view).querySelectorAll('.generic-arg'));
    expect(
      rows.map((row) => [
        row.querySelector('.generic-key')?.textContent,
        row.querySelector('.generic-value').textContent,
      ]),
    ).toEqual([
      ['per_page', '30'],
      ['state', 'open'],
    ]);
    expect(card(view).textContent).not.toContain('{"state"');
    expect(card(view).querySelector('.tool-pre')).toHaveTextContent(
      'three issues',
    );
  });

  it('bounds a generic tool’s argument list behind show more', async () => {
    const args = {};
    for (let i = 0; i < 12; i += 1) {
      args['key' + String(i)] = 'value ' + String(i);
    }
    const view = renderTool({ name: 'mcp__x', args: JSON.stringify(args) });
    expect(card(view).querySelectorAll('.generic-arg')).toHaveLength(8);
    const more = card(view).querySelector('.tool-more');
    expect(more).toHaveTextContent('Show 4 more args');
    await fireEvent.click(more);
    expect(card(view).querySelectorAll('.generic-arg')).toHaveLength(12);
  });

  it('copies a card’s own text through the clipboard', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal('navigator', { clipboard: { writeText } });
    const view = renderTool({
      name: 'shell',
      args: JSON.stringify({ command: 'echo hi' }),
      result: 'hi',
    });
    const copy = card(view).querySelector('.tool-copy');
    await fireEvent.click(copy);
    expect(writeText).toHaveBeenCalledWith('echo hi');
    await screen.findByText('Copied');
    vi.unstubAllGlobals();
  });

  it('renders an ask tool call as a question with its options', () => {
    const view = renderTool({
      name: 'ask',
      args: JSON.stringify({ question: 'Ship it?', options: ['Yes', 'No'] }),
      result: '',
    });
    expect(card(view).dataset.tool).toBe('ask');
    expect(card(view).querySelector('.tool-question-text')).toHaveTextContent(
      'Ship it?',
    );
    expect(
      Array.from(card(view).querySelectorAll('.tool-option')).map(
        (row) => row.textContent,
      ),
    ).toEqual(['1. Yes', '2. No']);
  });

  it('keeps an error card’s tail in the header and shows the failure text', () => {
    const view = renderTool({
      name: 'grep',
      args: JSON.stringify({ pattern: 'x' }),
      result: 'bad regex: unclosed group',
      status: 'err',
    });
    expect(card(view).querySelector('.tool-error-tail')).toHaveTextContent(
      'bad regex: unclosed group',
    );
    expect(card(view).querySelector('.tool-empty')).toHaveTextContent(
      'no matches',
    );
  });
});
