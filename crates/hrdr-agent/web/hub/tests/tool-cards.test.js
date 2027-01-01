import { fireEvent, render, screen } from '@testing-library/svelte';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import TranscriptItem from '../src/lib/TranscriptItem.svelte';
import { resetMarkdownState } from '../src/lib/markdown.js';

function renderItem(overrides) {
  return render(TranscriptItem, {
    props: {
      item: {
        id: 'item-1',
        type: 'tool',
        name: 'read',
        status: 'ok',
        args: '{"path":"src/app.rs"}',
        output: null,
        result: null,
        ...overrides,
      },
      onAskReply: vi.fn(),
    },
  });
}

describe('TranscriptItem tool cards', () => {
  beforeEach(() => {
    resetMarkdownState();
  });

  it('starts as one summary line and opens on a tap', async () => {
    const view = renderItem({ result: '1: file body' });
    const card = view.container.querySelector('details.tool-card');
    expect(card).not.toBeNull();
    expect(card.open).toBe(false);
    expect(view.container.querySelector('.tool-name')).toHaveTextContent(
      'read'
    );
    expect(view.container.querySelector('.tool-headline')).toHaveTextContent(
      'src/app.rs'
    );
    expect(view.container.querySelector('.tool-label')).toHaveTextContent(
      'Content'
    );
    expect(view.container.querySelector('.code-text')).toHaveTextContent(
      'file body'
    );
    const summary = view.container.querySelector('summary.tool-head');
    await fireEvent.click(summary);
    expect(card.open).toBe(true);
    await fireEvent.click(summary);
    expect(card.open).toBe(false);
  });

  it("draws a shell call's command and output once each", () => {
    const view = renderItem({
      name: 'shell',
      args: '{"command":"echo hi"}',
      result: 'same line\n',
    });
    const pres = Array.from(view.container.querySelectorAll('.tool-pre'));
    expect(pres).toHaveLength(1);
    expect(view.container.querySelector('.tool-terminal')).toHaveTextContent(
      '$ echo hi'
    );
    expect(pres[0]).toHaveTextContent('same line');
    expect(pres[0].textContent).toBe('same line');
    expect(view.container.textContent.match(/same line/g)).toHaveLength(1);
    expect(view.container.textContent).not.toContain('{"command"');
    expect(screen.queryByText('Result')).not.toBeInTheDocument();
  });

  it("keeps last lines of a failed call visible in the summary", () => {
    const view = renderItem({
      name: 'shell',
      status: 'err',
      args: '{"command":"false"}',
      result: 'first\nsecond\nthird\nfourth\n',
    });
    const tail = view.container.querySelector('.tool-error-tail');
    expect(tail).toHaveTextContent('second');
    expect(tail).toHaveTextContent('third');
    expect(tail).toHaveTextContent('fourth');
    expect(tail).not.toHaveTextContent('first');
  });

  it('renders edit diffs with coloured line classes', () => {
    const view = renderItem({
      name: 'edit',
      args: '{"path":"x.rs","old_string":"old","new_string":"new"}',
      result: '--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-old\n+new\n context\n',
    });
    const diff = view.container.querySelector('.tool-diff');
    expect(diff).not.toBeNull();
    expect(diff.querySelector('.diff-add')).toHaveTextContent('+new');
    expect(diff.querySelector('.diff-remove')).toHaveTextContent('-old');
    expect(diff.querySelector('.diff-hunk')).toHaveTextContent('@@ -1 +1 @@');
    expect(diff.querySelector('.diff-context').textContent).toBe(' context');
  });
});

describe('TranscriptItem question cards', () => {
  it('stacks full-width options and offers a neutral chat and dismiss action', async () => {
    const onAskReply = vi.fn();
    const view = render(TranscriptItem, {
      props: {
        item: {
          id: 'q1',
          type: 'ask',
          requestId: 'req-1',
          question: 'Pick',
          options: ['A', 'B'],
          status: '',
          pending: false,
          outcome: null,
        },
        onAskReply,
      },
    });
    const buttons = Array.from(
      view.container.querySelectorAll('.interactive-actions .btn')
    );
    expect(buttons.map((button) => button.textContent.trim())).toEqual([
      '1. A',
      '2. B',
      'Chat about it',
      'Dismiss',
    ]);
    const chat = screen.getByRole('button', { name: 'Chat about it' });
    expect(chat).not.toHaveClass('btn-primary');
    const dismiss = screen.getByRole('button', { name: 'Dismiss' });
    expect(dismiss).not.toHaveClass('btn-primary');
    await fireEvent.click(dismiss);
    expect(onAskReply).toHaveBeenCalledWith('req-1', null, false, 'q1');
  });
});
