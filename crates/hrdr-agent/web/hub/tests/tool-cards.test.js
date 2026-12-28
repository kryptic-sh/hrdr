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
    const view = renderItem({ result: 'file body' });
    const card = view.container.querySelector('details.tool-card');
    expect(card).not.toBeNull();
    expect(card.open).toBe(false);
    expect(view.container.querySelector('.tool-name')).toHaveTextContent(
      'read'
    );
    expect(view.container.querySelector('.tool-headline')).toHaveTextContent(
      'src/app.rs'
    );
    expect(view.container.querySelector('.tool-pre')).toHaveTextContent(
      '{"path":"src/app.rs"}'
    );
    const summary = view.container.querySelector('summary.tool-head');
    await fireEvent.click(summary);
    expect(card.open).toBe(true);
    await fireEvent.click(summary);
    expect(card.open).toBe(false);
  });

  it("shows a shell call's streamed output once", () => {
    const view = renderItem({
      name: 'shell',
      args: '{"command":"echo hi"}',
      output: 'same line\n',
      result: 'same line\n',
    });
    const pres = Array.from(view.container.querySelectorAll('.tool-pre'));
    expect(pres).toHaveLength(2);
    expect(pres[0]).toHaveTextContent('{"command":"echo hi"}');
    expect(pres[1]).toHaveTextContent('same line');
    expect(view.container.querySelectorAll('.tool-pre')[1].textContent).toBe(
      'same line\n'
    );
    expect(view.container.textContent.match(/same line/g)).toHaveLength(1);
    expect(screen.queryByText('Result')).not.toBeInTheDocument();
  });

  it("prefers a shell call's longer streamed output over its result", () => {
    const view = renderItem({
      name: 'shell',
      args: '{"command":"echo hi"}',
      output: 'line one\nline two\nline three\nline four\n',
      result: 'line one\n',
    });
    const pres = Array.from(view.container.querySelectorAll('.tool-pre'));
    expect(pres).toHaveLength(2);
    expect(pres[1].textContent).toBe(
      'line one\nline two\nline three\nline four\n'
    );
    expect(screen.queryByText('Result')).not.toBeInTheDocument();
  });

  it('keeps last lines of a failed call visible in the summary', () => {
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

  it("tails a failed shell call's streamed output rather than its error result", () => {
    const view = renderItem({
      name: 'shell',
      status: 'err',
      args: '{"command":"false"}',
      output: 'alpha\nbravo\ncharlie\ndelta\n',
      result: 'Error: truncated head',
    });
    const tail = view.container.querySelector('.tool-error-tail');
    expect(tail).toHaveTextContent('bravo');
    expect(tail).toHaveTextContent('charlie');
    expect(tail).toHaveTextContent('delta');
    expect(tail).not.toHaveTextContent('alpha');
    expect(view.container.textContent).not.toContain('Error: truncated head');
    const pres = Array.from(view.container.querySelectorAll('.tool-pre'));
    expect(pres[1].textContent).toBe('alpha\nbravo\ncharlie\ndelta\n');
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
