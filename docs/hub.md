# Hub

How `hrdr hub`'s PWA is built, what its stream replays, how the API behaves
while a session is offline, and the hub's known limitations.

## PWA stack

The PWA framework and toolchain decisions are resolved (2026-12-20): the PWA is
Svelte 5/Vite with embedded built assets, strict CSP, service-worker v2, Vitest
unit/component tests, Playwright headless-Chromium E2E and the PWA freshness
gate in the CI `linux` job, and it renders sanitized GFM Markdown (`marked`
18.4.2 + `DOMPurify` 3.5.1, exact-pinned) with per-entry LRU caching, debounced
streaming parses, measured-height windowed transcripts, sticky-bottom/trim
scroll anchoring, bounded retention and the Markdown parser/cache microbenchmark
harness.

## Stream replay

Each session's SSE replay ring is bounded by `DEFAULT_HUB_REPLAY_CAPACITY`
events and `DEFAULT_HUB_REPLAY_MAX_BYTES` (`HUB_CHILD_REPLAY_CAPACITY` and
`HUB_CHILD_REPLAY_MAX_BYTES` for a sub-agent's view). A model streams a delta
per token, so a run of consecutive deltas of one kind (text, reasoning, or one
tool call's output, up to `HUB_EVENT_TEXT_MAX_BYTES` of text) takes one slot
while it streams. Each of its deltas is still kept as its own event, with an
envelope of its own, so under the byte cap a run of small deltas would push out
older events by itself: when the bytes run out, what the run has streamed so far
is folded into one event that the run goes on from, at most each time the events
after that fold outweigh it. When a run ends on a full ring it is folded into
one event carrying the run's last `seq`; runs that ended while there was room
are folded together once the ring fills, and the oldest events are evicted only
if that is not enough (`HubSessionRecord::push_event` in
`crates/hrdr-agent/src/hub/server/store.rs`). Without the fold one long reply
filled the ring and a (re)connecting PWA replayed no tool cards. A
`Last-Event-ID` inside a folded run gets only the text after it. Replayed `seq`s
can therefore skip ahead with no `gap` control: a `gap` means events were
evicted, a skip means they were folded into the next one. The node's own resend
outbox (`HUB_REPLAY_CAPACITY`) does not fold; see the
[backlog item](backlog/hub-client-outbox-evicts-tool-events.md).

## API and stream behaviour offline

Unknown session IDs return 404, and command endpoints for offline sessions
return 409 `"session is offline"`. Only the embedded PWA preserves the selected
session and cursor across offline periods; other API/SSE clients must implement
their own retry/cursor handling.

## Known limitations

- **Tailscale sign-out cannot revoke hub identity.** In Tailscale mode the PWA
  deliberately shows no bearer form or Sign out button: Tailscale manages
  logout, and the hub trusts the `Tailscale-User-Login` header, so the PWA
  cannot revoke or switch the hub-side identity (loopback header spoofing
  remains a deployment concern). Changing it waits on the hub's open remote-auth
  decision.
