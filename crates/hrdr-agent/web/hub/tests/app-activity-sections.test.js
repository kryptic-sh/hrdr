import { fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import { beforeEach, describe, expect, it } from 'vitest';
import App from '../src/App.svelte';
import { resetMarkdownState } from '../src/lib/markdown.js';
import { CoreTranscript } from '../src/lib/transcript-core-view.js';
import { Transcript } from '../wasm/transcript_core.js';
import {
  authResponse,
  capturePollTimer,
  controllableSse,
  hangingStreamResponse,
  installFetch,
  jsonResponse,
  makeSession,
  sseFrame,
  sseResponse,
} from './helpers.js';

function installStream(stream) {
  let calls = 0;
  installFetch((path) => {
    if (path === '/api/auth') return authResponse('bearer');
    if (path === '/api/sessions')
      return jsonResponse([makeSession({ run_state: 'running' })]);
    if (path === '/api/sessions/hs_a/stream') {
      calls += 1;
      return calls === 1 ? stream() : hangingStreamResponse();
    }
    throw new Error('unexpected fetch ' + path);
  });
}

async function waitForStream() {
  await waitFor(() =>
    expect(document.querySelector('.app')).toHaveAttribute(
      'data-transcript-core',
      'ready'
    )
  );
}

// The transcript's rows as the reader sees them: one entry per mounted row,
// members of an activity section included.
function renderedRows() {
  return Array.from(document.querySelectorAll('.transcript-item')).map((row) =>
    row.textContent.replace(/\s+/g, ' ').trim()
  );
}

describe('hub PWA activity sections from the shared core', () => {
  beforeEach(() => {
    resetMarkdownState();
  });

  it("groups a run of thinking and tool calls under the core's summary line", async () => {
    capturePollTimer();
    const stream = controllableSse();
    installStream(() => stream.response);
    render(App);
    await waitForStream();

    stream.push(
      sseFrame(1, 'turn_start') +
        sseFrame(2, 'reasoning_delta', { text: 'think it through' }) +
        sseFrame(3, 'tool_start', {
          id: 'c1',
          name: 'shell',
          args: '{"command":"ls"}',
        }) +
        sseFrame(4, 'tool_output', { id: 'c1', chunk: 'a\nb\n' }) +
        sseFrame(5, 'tool_end', {
          id: 'c1',
          name: 'shell',
          result: 'a\nb\n',
          ok: true,
        }) +
        sseFrame(6, 'text_delta', { text: 'done' })
    );

    await waitFor(() =>
      expect(document.querySelectorAll('.activity-section')).toHaveLength(1)
    );
    const section = document.querySelector('.activity-section');
    const summary = section.querySelector('.activity-summary');
    // The summary line is the core's (`ActivitySection::text`), not the page's.
    expect(summary).toHaveTextContent('Thought for 0s · ran 1 command');
    // A section arrives collapsed, as the TUI's does: the summary line alone.
    expect(summary).toHaveAttribute('aria-expanded', 'false');
    expect(section.querySelector('.activity-members')).toBeNull();

    // One click on the summary lists the members, the core's order kept.
    await fireEvent.click(summary);
    expect(summary).toHaveAttribute('aria-expanded', 'true');
    const members = Array.from(
      section.querySelectorAll('.activity-members > .activity-member')
    );
    expect(members).toHaveLength(2);
    expect(members[0].querySelector('.reasoning-body')).toHaveTextContent(
      'think it through'
    );
    expect(members[1].querySelector('.tool-name')).toHaveTextContent('shell');
    expect(members[1].querySelector('.tool-badge')).toHaveTextContent('ok');
    // The reply after the run is a row of its own, outside the section.
    expect(document.querySelectorAll('.msg-assistant')).toHaveLength(1);
    expect(section.querySelector('.msg-assistant')).toBeNull();
    stream.close();
  });

  it("lists a section's members and folds them away on the summary line", async () => {
    capturePollTimer();
    const stream = controllableSse();
    installStream(() => stream.response);
    render(App);
    await waitForStream();

    stream.push(
      sseFrame(1, 'tool_start', {
        id: 'c1',
        name: 'read',
        args: '{"path":"a.rs"}',
      }) +
        sseFrame(2, 'tool_end', {
          id: 'c1',
          name: 'read',
          result: 'body',
          ok: true,
        })
    );
    await waitFor(() =>
      expect(document.querySelector('.activity-summary')).toHaveTextContent(
        'read 1 file'
      )
    );
    const summary = document.querySelector('.activity-summary');
    expect(summary).toHaveAttribute('aria-expanded', 'false');
    expect(document.querySelector('.tool-card')).toBeNull();

    await fireEvent.click(summary);
    expect(summary).toHaveAttribute('aria-expanded', 'true');
    expect(document.querySelector('.tool-card')).not.toBeNull();

    await fireEvent.click(summary);
    expect(summary).toHaveAttribute('aria-expanded', 'false');
    expect(document.querySelector('.tool-card')).toBeNull();

    await fireEvent.click(summary);
    expect(summary).toHaveAttribute('aria-expanded', 'true');
    expect(document.querySelector('.tool-card')).not.toBeNull();
    stream.close();
  });

  it("keeps a section the reader opened listed as live updates arrive", async () => {
    capturePollTimer();
    const stream = controllableSse();
    installStream(() => stream.response);
    render(App);
    await waitForStream();

    stream.push(
      sseFrame(1, 'tool_start', {
        id: 'r1',
        name: 'read',
        args: '{"path":"a.rs"}',
      })
    );
    await waitFor(() =>
      expect(document.querySelector('.activity-summary')).toBeTruthy()
    );
    const summary = document.querySelector('.activity-summary');
    await fireEvent.click(summary);
    expect(summary).toHaveAttribute('aria-expanded', 'true');

    // The section grows and its summary moves on: the reader's click holds.
    stream.push(
      sseFrame(2, 'tool_start', {
        id: 'r2',
        name: 'read',
        args: '{"path":"b.rs"}',
      }) +
        sseFrame(3, 'tool_end', {
          id: 'r1',
          name: 'read',
          result: 'x',
          ok: true,
        }) +
        sseFrame(4, 'tool_end', {
          id: 'r2',
          name: 'read',
          result: 'y',
          ok: true,
        })
    );
    await waitFor(() =>
      expect(document.querySelector('.activity-summary')).toHaveTextContent(
        'read 2 files'
      )
    );
    expect(summary).toHaveAttribute('aria-expanded', 'true');
    expect(document.querySelectorAll('.activity-members .tool-card')).toHaveLength(
      2
    );
    stream.close();
  });

  it("keeps a section's summary in step as its tools run and settle", async () => {
    capturePollTimer();
    const stream = controllableSse();
    installStream(() => stream.response);
    render(App);
    await waitForStream();

    stream.push(
      sseFrame(1, 'tool_start', {
        id: 'r1',
        name: 'read',
        args: '{"path":"a.rs"}',
      }) +
        sseFrame(2, 'tool_start', {
          id: 'r2',
          name: 'read',
          args: '{"path":"a.rs"}',
        })
    );
    await waitFor(() =>
      expect(document.querySelector('.activity-summary')).toBeTruthy()
    );
    // The reader lists the section, so the member cards are on the page.
    await fireEvent.click(document.querySelector('.activity-summary'));
    await waitFor(() =>
      expect(
        Array.from(document.querySelectorAll('.tool-badge')).map((badge) =>
          badge.textContent.trim()
        )
      ).toEqual(['running', 'running'])
    );
    // Nothing has settled, so the summary line carries no text — never the
    // progressive verb the old folding wrote.
    expect(document.querySelector('.activity-summary').textContent.trim()).toBe(
      ''
    );

    stream.push(
      sseFrame(3, 'tool_start', {
        id: 'r3',
        name: 'read',
        args: '{"path":"b.rs"}',
      }) +
        sseFrame(4, 'tool_end', {
          id: 'r1',
          name: 'read',
          result: 'x',
          ok: true,
        }) +
        sseFrame(5, 'tool_end', {
          id: 'r2',
          name: 'read',
          result: 'y',
          ok: false,
        }) +
        sseFrame(6, 'tool_end', {
          id: 'r3',
          name: 'read',
          result: 'z',
          ok: true,
        })
    );
    await waitFor(() =>
      expect(document.querySelector('.activity-summary')).toHaveTextContent(
        'read 2 files'
      )
    );
    expect(
      Array.from(document.querySelectorAll('.tool-badge')).map((badge) =>
        badge.textContent.trim()
      )
    ).toEqual(['ok', 'error', 'ok']);
    stream.close();
  });

  it('breaks a section where the core does and keeps a section per run', async () => {
    capturePollTimer();
    const stream = controllableSse();
    installStream(() => stream.response);
    render(App);
    await waitForStream();

    stream.push(
      sseFrame(1, 'tool_start', {
        id: 'c1',
        name: 'shell',
        args: '{"command":"ls"}',
      }) +
        sseFrame(2, 'tool_end', {
          id: 'c1',
          name: 'shell',
          result: 'x',
          ok: true,
        }) +
        sseFrame(3, 'tool_start', {
          id: 'e1',
          name: 'edit',
          args: '{"path":"a.rs","old_string":"old","new_string":"new"}',
        }) +
        sseFrame(4, 'tool_end', {
          id: 'e1',
          name: 'edit',
          result: '--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n',
          ok: true,
        }) +
        sseFrame(5, 'tool_start', {
          id: 'c2',
          name: 'shell',
          args: '{"command":"pwd"}',
        }) +
        sseFrame(6, 'tool_end', {
          id: 'c2',
          name: 'shell',
          result: '/',
          ok: true,
        })
    );

    await waitFor(() =>
      expect(document.querySelectorAll('.activity-section')).toHaveLength(2)
    );
    const summaries = Array.from(
      document.querySelectorAll('.activity-summary')
    ).map((node) => node.textContent.trim());
    expect(summaries).toEqual(['ran 1 command', 'ran 1 command']);
    // Each section starts collapsed; the edit call is a row of its own.
    await fireEvent.click(document.querySelectorAll('.activity-summary')[0]);
    await fireEvent.click(document.querySelectorAll('.activity-summary')[1]);
    // `edit` renders in full, outside either section.
    expect(document.querySelectorAll('.tool-card')).toHaveLength(3);
    expect(
      document.querySelectorAll('.activity-section .tool-name')
    ).toHaveLength(2);
    expect(document.querySelector('.tool-diff')).not.toBeNull();
    stream.close();
  });

  it('keeps an earlier finished card when a provider repeats a tool-call id', async () => {
    capturePollTimer();
    const stream = controllableSse();
    installStream(() => stream.response);
    render(App);
    await waitForStream();

    // Providers that number tool calls per request (`call_0`, `call_1`) reuse
    // an id across turns. The core's `open_tool` matches only an open call, so
    // the finished card is never overwritten.
    stream.push(
      sseFrame(1, 'tool_start', {
        id: 'call_0',
        name: 'read',
        args: '{"path":"first.rs"}',
      }) +
        sseFrame(2, 'tool_end', {
          id: 'call_0',
          name: 'read',
          result: 'first body',
          ok: true,
        }) +
        sseFrame(3, 'turn_end') +
        sseFrame(4, 'tool_start', {
          id: 'call_0',
          name: 'read',
          args: '{"path":"second.rs"}',
        }) +
        sseFrame(5, 'tool_end', {
          id: 'call_0',
          name: 'read',
          result: 'second body',
          ok: true,
        })
    );
    await waitFor(() =>
      expect(document.querySelector('.activity-summary')).toHaveTextContent(
        'read 2 files'
      )
    );
    await fireEvent.click(document.querySelector('.activity-summary'));
    await waitFor(() =>
      expect(document.querySelectorAll('.tool-card')).toHaveLength(2)
    );
    const cards = Array.from(document.querySelectorAll('.tool-card'));
    expect(cards[0]).toHaveTextContent('first.rs');
    expect(cards[0]).toHaveTextContent('first body');
    expect(cards[1]).toHaveTextContent('second.rs');
    expect(cards[1]).toHaveTextContent('second body');
    stream.close();
  });

  it('draws a reply after a thought whose first chunk was whitespace', async () => {
    capturePollTimer();
    const stream = controllableSse();
    installStream(() => stream.response);
    render(App);
    await waitForStream();

    // The core judges a whitespace-only chunk an empty assistant turn
    // (`activity_role`): it is absorbed into the thought's section and drawn
    // nowhere, and the reply's first real chunk arrives as an `append_text`
    // alone once the entry breaks the section.
    stream.push(
      sseFrame(1, 'reasoning_delta', { text: 'think' }) +
        sseFrame(2, 'text_delta', { text: '\n' }) +
        sseFrame(3, 'text_delta', { text: 'Hello' })
    );
    await waitFor(() =>
      expect(document.querySelector('.msg-assistant')).toHaveTextContent(
        'Hello'
      )
    );
    expect(document.querySelector('.activity-summary')).toHaveTextContent(
      'Thought for 0s'
    );
    // The reply is a row of its own, outside the section that held the thought.
    expect(
      document.querySelector('.activity-section .msg-assistant')
    ).toBeNull();
    expect(document.querySelectorAll('.msg-assistant')).toHaveLength(1);
    stream.close();
  });

  it("folds a thought whose first chunk was whitespace under the core's summary", async () => {
    capturePollTimer();
    const stream = controllableSse();
    installStream(() => stream.response);
    render(App);
    await waitForStream();

    // An empty thought draws nothing; once its text arrives the core reports
    // it as a section member, so it is the section's row and carries the
    // section's summary line.
    stream.push(
      sseFrame(1, 'reasoning_delta', { text: '\n' }) +
        sseFrame(2, 'reasoning_delta', { text: 'more' })
    );
    await waitFor(() =>
      expect(document.querySelector('.activity-summary')).toBeTruthy()
    );
    await fireEvent.click(document.querySelector('.activity-summary'));
    await waitFor(() =>
      expect(
        document.querySelector('.activity-section .reasoning-body')
      ).toHaveTextContent('more')
    );
    // The thought is still streaming, so nothing has settled: the section has
    // its summary line, with no text yet.
    expect(document.querySelector('.activity-summary').textContent.trim()).toBe(
      ''
    );
    expect(document.querySelectorAll('.reasoning-body')).toHaveLength(1);
    stream.close();
  });

  it('renders the same transcript live and from one replayed batch', async () => {
    const frames = [
      sseFrame(1, 'turn_start'),
      sseFrame(2, 'reasoning_delta', { text: 'think' }),
      sseFrame(3, 'tool_start', {
        id: 'c1',
        name: 'shell',
        args: '{"command":"ls"}',
      }),
      sseFrame(4, 'tool_output', { id: 'c1', chunk: 'out\n' }),
      sseFrame(5, 'tool_end', {
        id: 'c1',
        name: 'shell',
        result: 'out\n',
        ok: true,
      }),
      sseFrame(6, 'text_delta', { text: 'Hello ' }),
      sseFrame(7, 'text_delta', { text: 'world' }),
      sseFrame(8, 'notice', { message: 'heads up' }),
      sseFrame(9, 'user_message', { text: 'typed' }),
    ];

    capturePollTimer();
    const live = controllableSse();
    installStream(() => live.response);
    const liveRender = render(App);
    await waitForStream();
    for (const frame of frames) {
      live.push(frame);
    }
    await waitFor(() =>
      expect(document.querySelector('.msg-user')).toHaveTextContent('typed')
    );
    await waitFor(() =>
      expect(document.querySelector('.activity-summary')).toBeTruthy()
    );
    // The reader lists the section, so its members are rows like live.
    await fireEvent.click(document.querySelector('.activity-summary'));
    await waitFor(() => expect(renderedRows()).toHaveLength(5));
    const liveRows = renderedRows();
    live.close();
    liveRender.unmount();

    // The same events in one SSE body: the hub's backfill for this page.
    installStream(() => sseResponse([frames.join('')]));
    render(App);
    await waitFor(() =>
      expect(document.querySelector('.activity-summary')).toHaveTextContent(
        'Thought for 0s · ran 1 command'
      )
    );
    await fireEvent.click(document.querySelector('.activity-summary'));
    await waitFor(() => expect(renderedRows()).toEqual(liveRows));
    expect(liveRows).toHaveLength(5);
    expect(liveRows[0]).toBe('Turn started');
    expect(liveRows[1]).toContain('Thought for 0s · ran 1 command');
    expect(liveRows[1]).toContain('think');
    expect(liveRows[1]).toContain('shell');
    expect(liveRows[2]).toBe('Hello world');
    expect(liveRows[3]).toBe('heads up');
    expect(liveRows[4]).toBe('typed');

    // The core's `fold` of the same records is the view the page drew: the
    // backfill above fed each event through `apply`, so the fold is the other
    // path, and both report the same sections and entries.
    const envelopes = frames.map((frame) =>
      JSON.parse(frame.slice(frame.indexOf('data: ') + 'data: '.length))
    );
    const core = new CoreTranscript(Transcript);
    try {
      const folded = core.foldHubEvents(
        envelopes.map((envelope) => ({ event: envelope.event, envelope }))
      );
      expect(folded.sections.map((section) => section.summary_text)).toEqual([
        'Thought for 0s · ran 1 command',
      ]);
      expect(folded.sections[0].members).toEqual([0, 1]);
      expect(folded.entries.map((entry) => entry.kind)).toEqual([
        'reasoning',
        'tool',
        'assistant',
        'system',
        'user',
      ]);
      const rows = renderedRows();
      expect(rows[0]).toBe('Turn started');
      expect(rows[1]).toContain(folded.sections[0].summary_text);
      expect(rows[2]).toBe(folded.entries[2].data);
      expect(rows[4]).toBe(folded.entries[4].data);
    } finally {
      core.free();
    }
  });

  it("folds a child session's transcript through the same core", async () => {
    capturePollTimer();
    installFetch((path) => {
      if (path === '/api/auth') return authResponse('bearer');
      if (path === '/api/sessions') {
        return jsonResponse([
          makeSession({
            hub_session_id: 'hc_child',
            session_id: 'child',
            session_name: 'sub-agent: edit',
            parent_hub_session_id: 'hs_a',
            run_state: 'finished',
          }),
        ]);
      }
      if (path === '/api/sessions/hc_child/stream') {
        return sseResponse([
          sseFrame(1, 'reasoning_delta', { text: 'child thought' }),
          sseFrame(2, 'tool_start', {
            id: 'c1',
            name: 'read',
            args: '{"path":"b.rs"}',
          }),
          sseFrame(3, 'tool_end', {
            id: 'c1',
            name: 'read',
            result: 'b',
            ok: true,
          }),
          sseFrame(4, 'text_delta', { text: 'child reply' }),
        ]);
      }
      throw new Error('unexpected fetch ' + path);
    });

    render(App);
    await waitFor(() =>
      expect(document.querySelector('.msg-assistant')).toHaveTextContent(
        'child reply'
      )
    );
    expect(document.querySelector('.activity-summary')).toHaveTextContent(
      'Thought for 0s · read 1 file'
    );
    await fireEvent.click(document.querySelector('.activity-summary'));
    expect(
      document.querySelector('.activity-members .reasoning-body')
    ).toHaveTextContent('child thought');
    expect(
      document.querySelector('.activity-members .tool-card .tool-name')
    ).toHaveTextContent('read');
  });
});
