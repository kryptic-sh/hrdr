# Hub

How `hrdr hub`'s PWA is built, what its stream replays, how the API behaves
while a session is offline, and the hub's known limitations.

## Goal

The hub UI is a **front-end shell over the shared core transcript** the TUI uses
(`hrdr-transcript`, built to `hrdr-transcript-wasm`): one entry model, one
reducer and one view model for both. The front end handles **layout and hub-only
logic** (transport, session list, connection state, web-specific interaction);
every transcript concern — folding, entries, display rules, grouping,
highlighting — is shared with the TUI through the core whenever possible,
instead of being re-implemented in JavaScript. Only what is genuinely
web-specific stays bespoke (owner goal, 2027-01-01).

## PWA stack

The PWA framework and toolchain decisions are resolved (2026-12-20): the PWA is
Svelte 5/Vite with embedded built assets, strict CSP, service-worker v3, Vitest
unit/component tests, Playwright headless-Chromium E2E and the PWA freshness
gate in the CI `linux` job, and it renders sanitized GFM Markdown (`marked`
18.4.2 + `DOMPurify` 3.5.1, exact-pinned) with per-entry LRU caching, debounced
streaming parses, measured-height windowed transcripts, sticky-bottom/trim
scroll anchoring, bounded retention and the Markdown parser/cache microbenchmark
harness.

- **Build and shell.** The Svelte 5/Vite/npm project lives in
  `crates/hrdr-agent/web/hub/` with a committed `package-lock.json` (`svelte`
  5.62.0, `vite` 8.4.4, `@sveltejs/vite-plugin-svelte` 7.3.3; Vitest 5.1.2,
  `@testing-library/svelte` 5.4.2, `@testing-library/jest-dom` 8.0.0, `jsdom`
  28.0.0 and `@playwright/test` 1.66.1). `scripts/build.mjs` runs Vite and
  generates `dist/sw.js`; `scripts/check-build.mjs` fails CI when the checked-in
  deterministic `dist/` differs; `build.rs` emits the embedded asset table
  (`HUB_PWA_ASSETS`) so the server serves `/`, `/index.html`, `/assets/*`,
  `/sw.js`, the manifest and icons with no runtime filesystem dependency, and
  answers a session path `/<hub_session_id>` with the shell. The transcript-core
  WASM artifact (`wasm/transcript_core.js` and `wasm/transcript_core_bg.wasm`,
  built deterministically by `scripts/build-wasm.mjs` with pinned rustc 1.100.1
  and wasm-bindgen-cli 0.2.131, checked by `scripts/check-wasm.mjs`) is checked
  in beside the PWA and built into `dist/assets/` as content-hashed
  `transcript_core-<hash>.js` and `transcript_core_bg-<hash>.wasm` (Vite
  `?url&no-inline` imports from `src/lib/transcript-core.js`);
  `scripts/build.mjs` fails when either asset is missing, the embedded table and
  the service-worker precache pick up every `/assets/*` file, and `build.rs`
  serves `.wasm` as `application/wasm`. CSP is `'self'` only plus
  `'wasm-unsafe-eval'` for the transcript core's WebAssembly (no inline
  script/style, no JavaScript `eval`, no CDN or external origin); hashed
  `/assets/*` are immutable, while HTML/`sw.js` and manifest/icons revalidate.
  Service-worker `SERVICE_WORKER_CACHE_NAME = "hrdr-hub-shell-v3"` precaches the
  versioned built shell, leaves API/SSE/auth/POST/cross-origin traffic and
  `/sw.js` unhandled, and clears old `hrdr-hub-shell-*` caches.
- **Shared transcript core.** `src/lib/transcript-core.js` is the PWA adapter
  that loads `hrdr-transcript-wasm` at boot and installs its `highlight_code`
  export through `setCodeHighlighter`; `main.js` runs it and records the outcome
  in `src/lib/transcript-core-status.svelte.js`. A load, fetch or compile
  failure throws `TranscriptCoreLoadError` naming the stage, is logged with
  `console.error`, and renders as the `#transcript-core-error` alert banner (the
  app root carries `data-transcript-core="loading|ready|failed"`); there is no
  JavaScript fallback for the core. Code blocks render plain when no highlighter
  is installed (the failure path included).
- **The transcript is the core's.** Every hub stream event that carries a
  transcript record — `user_message`, `text_delta`, `reasoning_delta`,
  `tool_start`, `tool_output`, `tool_end`, `notice` — goes into the loaded core
  as a stamped `Event` (`apply`, one event at a time) and the core's incremental
  patch builds the page's items: an entry push, a text or result append, a
  thought's settle and a tool call's end arrive as the core's own operations
  (`src/lib/transcript-core-view.js` is that one translation and the place the
  patch is applied to the cached entries and sections). The stamp is the hub
  envelope's: its `seq` is the session stream's own sequence and its `ts` is
  unix seconds, which the core wants in milliseconds. Nothing in the page folds,
  coalesces, groups or times the transcript: the open-tail role and the tool
  card map are gone, and the core's rules hold in their place — a `tool_output`
  or `tool_end` for a call the transcript never opened draws nothing, a tool
  entry holds its end's result, a thought's duration and every activity summary
  come from the core. `src/lib/transcript-items.js` maps that view to the page's
  render items and re-decides each entry's item and section home from the core's
  view after every patch, because a core entry's role is judged on its trimmed
  text (`activity_role`): an entry that arrives whitespace-only is absorbed and
  drawn nowhere, and becomes a section member, or a reply with a row of its own,
  once its text arrives. The hub's stamp is unix seconds, so a thought's
  duration is whole seconds and a sub-second thought reads `Thought for 0s`; the
  hub's replay delta-run fold stamps a merged run with its last event's
  envelope, so a reload can settle a thought to a different duration than the
  live stream showed. The hub's own events (`turn_start`, `turn_end`,
  `status_update`, `ask_prompt`, `ask_queue`, `usage`) are page state, not
  records, and stay where they are. The same path serves a child session's
  transcript.
- **Activity sections.** The core's unified sections come over the bridge with
  their summary line (`summary_text`, `ActivitySection::text()`) and
  `ActivitySection.svelte` renders each one: the core's summary over its member
  rows, which the reader folds away and back with the summary itself. Which
  entries a section groups, their order and the summary text are the core's;
  whether a section is listed and each member's own body (`<details>`) stay the
  page's transient state. A section starts collapsed — the summary line alone,
  as the TUI's `ActivitySectionState::Collapsed` — and a click on the summary
  lists its member rows; a section the reader opened stays open across live
  updates. `edit` and `replace` calls break a section and render in full, and
  the summary counts only settled work, so it is empty until a member finishes
  and never animates.
- **A card per tool.** A tool entry draws through its own renderer, not one
  generic card: `src/lib/tools/view.js` takes the page's render item for it —
  `{ name, args, result, status }`, the whole of what the core's
  `EntryKind::Tool` gives the page (`toolRenderFields` in
  `src/lib/transcript-core-view.js`) — and maps it onto a card family, and a
  pure per-family parser beside it turns the tool's own arg and result text into
  the card's detail (`shell`, `read`/`write`, `edit`/`replace` diff and `[lsp]`
  diagnostics — `[lsp]` from `edit`, `[<rel>] [lsp]` from `replace` —
  `grep`/`find` matches, `ls`/`tree`, `git` status and log, the todo list diff,
  the goal tools' state, `agent`, `fetch`/`search` outside the untrusted
  envelope, whose closing tag must carry the nonce its opening tag named,
  `memory_*`, `ask`, and the generic key/value card for any other tool). A call
  whose args are a non-empty string that is not the JSON object its family reads
  — bare string args, an ACP title — falls back rather than drawing an empty
  card: `shell` reads the string as its command, and every other family hands
  the call to the generic card; a call with no args at all keeps its own family,
  and `git status` is read as change rows only when the call asked for
  `--short`/`-s`/`--porcelain`, so prose and a `##` branch header stay output.
  `todo_list`, `todo_create` and `todo_update` render as a visual list diff
  against the call's own args: items the call added carry a `NEW` badge,
  cancelled ones are struck through with a `−` marker, items a `todo_update`
  named show what changed (`status → completed`, `reworded`, its link), and the
  rest stay plain. Every card keeps the TUI's information — headline, an
  ok/running/error badge, the last lines of a failure in the header,
  colour-classified diff lines, and a failed call's own error text in place of
  an empty state — with the phone's 44px header and control targets and 12px
  text floor. What is cut behind a show-more control is what can grow without
  bound from one call: a tool's output, a file's body, a patch (`edit`,
  `replace`, `git diff`), a directory tree and a generic tool's argument list.
  The row lists a card draws whole are `git status` rows, `git log` commits,
  `grep` groups, todo rows, `ls` entries and search hits; a card's own blocks do
  not bound them, and the transcript scrolls the card. Content stays escaped
  text: a link is drawn only through `safeUrl`, which accepts an absolute
  `http(s)` URL and refuses everything else, a headline goes through the same
  label sanitizer `toolHeadline` uses, and an arg row is clipped to one line
  rather than dumping raw JSON.
- **What stays bespoke.** Markdown parsing, sanitization and cache, scroll
  windowing and retention, scroll anchoring, the turn dividers, the usage status
  strip, ask cards, the `transcript-notice` item, the queued-prompt marker, the
  sent-prompt echo claim and command note, the error-card memory, auth and
  offline UI, and every transcript item component: `TranscriptItem.svelte` draws
  one entry from the fields the core's entry kind gives it.
- **One usage readout.** A `usage` event (`HubEvent::Usage`) states the tokens
  and costs after every model round. The TUI shows usage once in its bottom
  status row, and the hub shows it once in `#usage-status`, a strip under the
  composer: `in: … · out: … · turn: $… · session: $…`, the cost parts present
  only when the event carries them. Each round replaces that one line instead of
  the transcript gaining an item, and the strip is cleared with the transcript a
  session switch or stream `Reset` clears.
- **Folding a batch.** `CoreTranscript.foldHubEvents` folds a batch of hub
  events into a full view (each event as the durable record line it stands for)
  for a history page or an offline cache. Neither exists yet — the hub writes
  its durable copy but serves no history endpoint — so nothing calls it yet; the
  live stream is `apply` per event. Loading the wire's canonical records instead
  of the `HubEvent` projection is [transcript-core](plan/transcript-core.md)
  Slice 6's second part.
- **A transcript waits for the core.** The core loads alongside the UI, so a
  transcript event that arrives first waits until it is ready, and a core that
  cannot load renders no transcript at all: the banner is the whole answer, with
  no JavaScript stand-in folding in the meantime. The waiting queue is bounded
  (`MAX_PENDING_CORE_EVENTS` in `src/lib/pending-core-events.js`, oldest event
  dropped), so a core that neither resolves nor fails does not grow it for the
  life of the page.
- **The composer while the browser is offline.** `browserOnline` in
  `src/App.svelte` starts from `navigator.onLine` and follows the window's
  `offline` and `online` events. While it is false Send is disabled and the
  composer's hint line says why in place of the key hint — one `role="status"`
  line that stays in the page and switches its text — and the transcript's
  offline notice states the same in the announced log, since a phone hides that
  hint. The draft stays editable, and a `Ctrl/Cmd+Enter` send is refused with a
  toast instead of posted; the `online` event turns Send back on. The
  session-load failure toast ("Failed to load sessions: …") is cleared by the
  next refresh that succeeds, while a send, reply or stream failure stays until
  the reader's next action. With nothing selected the transcript notice says how
  to start: pick a session under Sessions, or run `/remote-control on` in an
  hrdr session.
- **Dim text clears WCAG AA.** `--text-dim` in `src/app.css` is the
  `--text-muted` value: the darkest grey that still clears 4.5:1 on every
  surface dim text sits on — the page background, the elevated panel, the tool
  card and the tinted user bubble. `tests/e2e/mobile.spec.js` computes each dim
  element's ratio against its own composited background.
- **Mobile viewport.** `src/app.css` keeps `.composer textarea` and
  `.auth-input` at a 16px font floor, the size below which iOS Safari zooms the
  visual viewport on focus, and declares `color-scheme: dark` on `:root` beside
  the `index.html` `color-scheme` meta so the browser paints dark UA chrome. The
  `viewport-fit=cover` shell reads the safe-area insets once into four `:root`
  properties (`--safe-top`, `--safe-right`, `--safe-bottom`, `--safe-left`, each
  defaulting to the matching `env(safe-area-inset-*)`) and adds them to the
  padding of the topbar, update banner, transcript, composer, drawer header and
  session list, and auth overlay; the update banner carries the top inset when
  it sits above the topbar so the two never double it, and the drawer's measured
  `--drawer-top` follows the inset-padded topbar. `index.html` sets
  `interactive-widget=resizes-content` on the viewport meta (browsers that
  honour it shrink the layout viewport for the soft keyboard; the
  `visualViewport` mirror covers the rest) and the app mirrors
  `window.visualViewport` into `--vvh` and `--vv-top` (`syncVisualViewport`, on
  mount and on every `visualViewport` resize or scroll), which size and offset
  the fixed `.app`, so the composer stays above the keyboard;
  `handleViewportResize` refits the composer and re-measures `--drawer-top` on a
  resize, while a scroll pan only re-syncs the variables and `--drawer-top`. The
  install metadata lives in `public/manifest.webmanifest` (`id: "/"`,
  `start_url: "/"`, `scope: "/"`, `display: "standalone"`, `orientation: "any"`
  since the layout is responsive in both orientations) and `index.html`
  (`apple-touch-icon` `sizes="180x180"` pointing at `public/icon-180.png`, a
  180×180 resize of `icon-512.png` served and precached alongside the other
  icons). Both manifest icons are full-bleed `#0d1117` with their artwork inside
  the maskable safe circle, so they stay `"any maskable"`, and there are no
  `shortcuts`: the app serves only `/` and `/<hub_session_id>` and creates no
  sessions, so no action exists to shortcut. The Sessions button (`#menu-btn`)
  toggles the drawer (`openDrawer`/`closeDrawer`) and carries `aria-expanded`
  and `aria-controls="sidebar"`; the drawer header has a phone-only
  `#drawer-close-btn`, the backdrop and a session pick still close it, opening
  moves focus to Close, closing returns it to the Sessions button and Escape
  closes an open drawer. On a phone the drawer slides in below the topbar, which
  is lifted above the drawer and its backdrop so the Sessions button stays
  clickable over the open drawer; the drawer's top is measured from the topbar's
  real bottom into `--drawer-top` (on mount, on a viewport or topbar resize, and
  when the update banner toggles) so a banner pushing the topbar down never
  covers the drawer header. `.transcript` and `.session-list` set
  `overscroll-behavior: contain` so their over-scroll does not chain to the
  document. Under `@media (max-width: 768px)` every 10–11px rule (machine header
  and badge, session meta and state pill, tool label and badge, the usage strip
  and stream badge, turn divider, failed-turn note) is raised to a 12px floor,
  and every control a thumb taps — buttons, the drawer's own controls, a session
  row, the sub-agent tabs, a card's summary and a tool card's header and
  controls — gets a 44px minimum height, while the desktop layout keeps its
  smaller sizes. The composer textarea (`resize: none`) grows with its draft
  from `scrollHeight`, clamped between the stylesheet's `min-height` and
  `max-height` (`fitComposer` in `src/lib/composer-autosize.js`, run by an
  `$effect` on the draft and on a viewport resize). `playwright.config.js` adds
  a `mobile-chromium` project on `devices["Pixel 7"]` whose `testMatch` limits
  it to `tests/e2e/mobile.spec.js` — the desktop specs drive the sidebar, which
  the ≤768px drawer hides, so they cannot pass on a phone viewport, and a phone
  spec in another file needs that regex widened. The spec asserts computed
  styles and rendered layout boxes at 390×844 and 360×800, and the unchanged
  desktop sizes and hidden drawer controls at 1024×800, in headless Chromium: it
  pins the CSS values and geometry, not iOS behaviour itself. Headless Chromium
  reports every `env(safe-area-inset-*)` as 0, so the spec injects non-zero
  `--safe-*` values and checks each box's padding grows by the inset, and it
  stubs the `VisualViewport` height and `offsetTop` getters to check
  `--vvh`/`--vv-top` drive the app's box, and it fetches the manifest, checks
  each icon's PNG size and its background ring outside the maskable safe circle,
  and checks the 180×180 `apple-touch-icon`; a real notch, home indicator, soft
  keyboard, iOS zoom and Android maskable crop still need a device check.
- **Desktop composer keys.** On a desktop keyboard — a device matching
  `(hover: hover) and (pointer: fine)` (`hasDesktopKeyboard` in
  `src/lib/composer-keys.js`) — the composer uses the TUI plain editor's
  bindings (`crates/hrdr-editor/src/plain.rs`): `Enter` sends, `Shift+Enter` and
  `Alt+Enter` insert a newline, and a trailing `\` before `Enter` inserts a
  newline with the backslash stripped. `Shift+Enter` with no pending backslash
  is left to the browser, which inserts the same newline and keeps the native
  undo stack; `Alt+Enter` (which inserts nothing by default) and the `\` escape
  are written by the page (`promptKeydownAction` + `handlePromptKeydown`),
  keeping the caret at the insertion point. `Ctrl+Enter` and `Cmd+Enter` send on
  every keyboard. In the TUI `Ctrl+Enter` is `interrupt_and_flush`
  (`crates/hrdr-tui/src/app/interrupt.rs`): on the main pane, when a turn is
  running and messages are queued, it sends the typed message and then
  interrupts that turn and relaunches it with the whole queue so those messages
  run now; a compaction ignores it and a live sub-agent pane only sends the
  message. The hub has no flush route (only `/api/sessions/<id>/cancel`, which
  interrupts the turn without delivering a queue), so a prompt sent while a turn
  runs stays queued until that turn ends, exactly as a plain send does. Enter
  while an IME is composing is left to the IME, and no chord without Enter is
  intercepted, so browser-reserved keys (`Ctrl/Cmd+C`, `Q`, `L`, `S`, `G`, `T`,
  `W`, `R`) keep working. A touch keyboard keeps `Enter` as a newline and leaves
  `Shift+Enter` and `Alt+Enter` to the browser. The pointer gate cannot tell a
  hybrid device from a plain one: a touchscreen 2-in-1 with a trackpad reports a
  fine pointer, so its on-screen keyboard's Enter sends, while a tablet with a
  hardware keyboard whose primary pointer is coarse keeps Enter as a newline.
  The hub has no slash/`@` completion popup, so there is no completion-first
  Enter, and no submission history — only per-session drafts kept in memory — so
  `Up`/`Down` stay native caret movement rather than TUI history/queue recall.
  The shortcut hint shows the desktop bindings on a fine-pointer device and
  `Ctrl/Cmd+Enter to send` elsewhere (the phone stylesheet hides it).
- **Markdown and streaming.** `src/lib/markdown.js` runs `marked` (GFM tables,
  strikethrough, fenced code) plus `DOMPurify` with a strict tag/attribute
  allowlist (only `language-*` classes survive on `code`/`pre` and only
  `hl-<rrggbb>` ones on `span`; scripts, styles, iframes, images, forms,
  SVG/MathML and event-handler/style attributes are rejected); URI allowlisting
  rejects `javascript:`/`data:`, and external `http(s):`/protocol-relative links
  get `target="_blank"` and `rel="noopener noreferrer"`. A fenced block is
  highlighted by its info string through the shared core (`src/lib/highlight.js`
  takes the WASM module's `highlight_code` export through `setCodeHighlighter`,
  which the PWA adapter installs at boot): each span is a
  `<span class="hl-<rrggbb>">` whose colour is a rule in `src/app.css` for the
  one `dark` theme the hub's styles use, a block no grammar claims (an unknown
  or absent language whose first line matches no grammar either;
  [transcript-core](transcript-core.md) lists the info strings the bundled set
  does not claim) renders as plain escaped text, and both paths keep the block's
  text byte for byte, so a streaming block grows without reflowing. A block
  rendered before a highlighter is installed is recoloured when one is
  installed: `setCodeHighlighter` clears the markdown cache and mounted
  `MarkdownText` blocks render again under the new highlighter. The core loads
  at boot through `src/lib/transcript-core.js`
  ([transcript-core](transcript-core.md) has the loader and its failure banner);
  if it cannot load, blocks stay plain and the page shows why. Markdown renders
  for assistant/user/reasoning/notice/error entries; tool args/output/result,
  turn dividers, ask cards and `transcript-notice` stay preformatted. Closed
  entries parse through a per-entry LRU cache (`MARKDOWN_CACHE_LIMIT = 200`); a
  streaming entry coalesces deltas onto one `STREAM_MARKDOWN_INTERVAL_MS = 60`
  timer (first pending delta schedules, later deltas do not reschedule, final
  close parses immediately through the cache) and only the active entry
  reparses.
- **Windowing and benchmark.** `src/lib/window.js` mounts a bounded window with
  per-row `ResizeObserver` heights, prefix sums/binary search and scroll
  anchoring (`WINDOW_ESTIMATE_HEIGHT = 72`, `WINDOW_OVERSCAN = 8`,
  `WINDOW_FALLBACK_VIEWPORT = 800`, `MAX_RETAINED_ITEMS = 1000`;
  `overflow-anchor: none` lets explicit stick/trim logic own scroll position,
  and measured height caches clear on width changes). While scrolled up, a
  measurement that changes the height of entries above the first visible one
  moves the scroll position by the same difference (`correctionFor` in
  `src/lib/scroll-correction.js` computes it for a whole microtask batch of
  measurements; `src/App.svelte` re-applies the anchor after the DOM flush), so
  the text under the reader stays still during wheel and touch scrolls without
  starting to follow the bottom. A finger owns the scroll until it lifts, and a
  swipe keeps owning it after `touchend` and a touch `pointerup`: the browser
  runs the swipe on momentum and reports it only as scroll events, so the hold
  lasts until those stop for `TOUCH_MOMENTUM_QUIET_MS` (`holdForTouchMomentum`
  in `src/App.svelte`), a finger coming down ends it, a `touchcancel` or
  `pointercancel` ends the gesture with no hold, and a scroll event within
  `TOUCH_MOMENTUM_RECENT_MS` of the lift re-arms the hold for a fling a janky
  frame let the quiet window outlast. Measurements that land during the hold are
  not applied one by one: `createHeldCorrection` keeps the layout they started
  from, and once the scroll settles `heldCorrectionFor` corrects once — anchored
  on the entry at the top of the viewport in the current layout, by how much the
  entries above it grew since the held layout — so a swipe's momentum is never
  moved by the page's own corrections. A trim drops a held layout: it re-indexes
  the entries and writes its own anchored scroll position.
  `npm run bench:transcript` (`scripts/bench-transcript.mjs`, run 2026-12-20, no
  DOM mount) measured a 2000-entry transcript with 20–28 mounted rows; 1300
  streaming deltas cost 2792.34 ms naive parse-per-delta versus 201.08 ms
  debounced+cached (67 parses), and closed-entry cache lookups over 21
  entries/11 calls cost 259.25 ms naive versus 22.39 ms cached. The script does
  not measure bundle sizes.
- **User prompts in the transcript.** Every prompt that becomes a user turn is a
  stored `HubEvent::UserMessage` in the session's stream: the TUI forwards each
  `AgentEvent::Steered` — the one event every user turn passes through, typed
  there, sent from the hub, or queued mid-turn — as one, while peer, tool and
  harness messages never emit it. A prompt the session runs as a local command
  (`!cmd`, `/name`) draws its `user` item here but opens no turn, so it has no
  stream entry. The page renders `user_message` as a normal `user` item — the
  shared core's `user` entry — and a prompt sent from this page draws that same
  item the moment it is submitted, before the hub answers: the core's entry for
  its echo binds to the item the send drew, and a send the hub refuses takes the
  row back with its claim, so a prompt shows once live and still appears from
  the replay after a reload or a session switch. A replayed opener lands ahead
  of the `turn_start` divider, which the session uploads before it.
- **Queued prompts.** A prompt sent while a turn runs — typed in the TUI, sent
  from this page, or a peer message, tool report or harness note waiting on the
  session — is drawn under the transcript with its badge until its turn drains
  it, the way the TUI draws its pending block. The queue is session state, not
  transcript history: the node reports the main pane's pending list on every
  `StatusUpdate` (`HubEvent::StatusUpdate.queued`, at most
  `HUB_EVENT_QUEUED_PROMPTS_MAX` prompts of `HUB_EVENT_QUEUED_PROMPT_MAX_BYTES`
  each, carrying the origin kind rather than a label), so one status states the
  whole queue and an empty one — omitted from the JSON — clears what the last
  put up, whether a turn started the prompt or a cancel discarded it. The hub
  keeps that status in the session's live stream like any other event, so a page
  that connects later, or reconnects after a hub restart, replays the queue as
  it stands. A node whose link comes back states its whole status again on its
  next drawn frame, so a hub that restarted learns a queue behind a running turn
  — whose spinner keeps the TUI drawing — without waiting for it to change; a
  status that changed while an idle session drew no frame waits for the next
  frame something else causes. `src/lib/queued-prompts.js` words the badge per
  origin (`Queued`, `Queued peer`, `Queued tool result`), and only the user's
  own prompt takes the prompt look: a peer's message or a tool's report draws as
  a notice, so a delivery the user did not write never reads as their own words.
  A prompt past its byte cap shows the truncation marker, and a queue past the
  cap shows its head — the prompts past it still run on the node.
- **Ask cards, the open queue and composer drafts.** A question is open while
  the session's `ask_queue` snapshot lists it: the node states the whole open
  queue (`HubEvent::AskQueue`, sent when it changes and when the link comes up,
  empty when nothing waits) because a queued question outlives the turn that
  asked it, so a run state cannot say it — it drops to `idle` when that turn
  ends. `settleAskCards` in `src/lib/stream-core.js` keeps a card open while its
  request id is in the queue, and closes it as soon as it leaves: "Answered
  here: …" (answered on this page), "Answered elsewhere" when the session moved
  on, or "No longer open" when it did not. An answer from this page and a card
  whose reply is on its way own themselves until the answer lands, a card the
  queue states again is reopened, and an unknown queue — before the first
  `ask_queue` — leaves every card as it is. The queue view above the composer
  (`src/lib/AskQueue.svelte`) lists every open question in arrival order with
  the TUI's `· N open` count once a second one waits, and answers any of them by
  its own request id; `openAsksFrom` in `src/lib/ask-queue.js` reads the
  snapshot. Where the page cannot answer — a view-only child session, an offline
  node — the entry and one line say so in place of the buttons. The composer
  keeps one in-memory draft per session id (`createDraftStore` in
  `src/lib/drafts.js`): switching stores and restores it, a sent prompt clears
  only its own session's draft, and a draft lives until sign-out — a session
  missing from one list (a hub restart, an evicted offline entry) keeps its
  draft for when it returns.
- **Sessions waiting for you come first.** `groupSessions` puts every session
  with an open question the page can answer — never a child session, which is
  view-only (and a sub-agent has no `ask` tool) — into one first block labelled
  "Waiting for you", in the order it already had; the machine groups follow
  below it as they were, without the waiting ones, and an empty group is not
  shown. Each waiting row carries its machine's label once the page shows more
  than one machine. Group keys are stable ("waiting", else the machine's
  fingerprint), so a state change re-rows only the session that changed, and the
  keyboard focus follows that row (`src/lib/row-focus.js`). Each refresh
  re-anchors to the order on screen (`mergeSessionOrder` in
  `src/lib/presentation.js`) because the server sorts by last-seen, which moves
  with every event — only a state change moves a row. A page with nothing
  selected opens the first session of that block (`planSelection` in
  `src/lib/stream-core.js`), and their count stands on the Sessions button with
  a screen-reader sentence and at the front of the tab title as `(2) hrdr hub`,
  zero showing neither.
- **Sub-agent transcripts.** A child session (`parent_hub_session_id`, derived
  by the hub from the parent's `ChildRegister`) is not a row of its own in the
  sidebar machine groups: `groupSessions` leaves it out there and the page draws
  it nested under the parent row it belongs to, named by `child_label` rather
  than the parent's `session_name` it inherited, with its own run state
  (`finished` included — `statusClass` in `src/lib/presentation.js`). A child
  whose parent is missing from the list keeps a row of its own, so a stale list
  never hides one. `#subagent-bar` above the transcript is the selector —
  `subagentTabs` gives the session in view's main transcript and its children,
  and the page draws no bar for a session with neither — with one tab per child
  showing that child's status dot. A tab is a session switch like any other, so
  the child's own stream replaces the main transcript instead of joining it, and
  the selection is the child's `hc_<hex>` id in the URL. A child session is view
  only, the hub answering every command route for one with 403: the composer is
  disabled (`Sub-agent transcripts are view only.`), Send and Cancel are off and
  the failed-turn note stays hidden. With nothing selected the page prefers a
  session of its own over an online sub-agent (`planSelection` in
  `src/lib/stream-core.js`).
- **The active session is in the page URL.** The selected session's
  `hub_session_id` is the URL's path, `/<hub_session_id>`
  (`src/lib/session-url.js`), so a reload or a deep link opens the session that
  was in view. On load the path is preferred over the default selection when
  that session exists; `history.replaceState` writes it on every selection
  change — a pick, an auto-select, a reconnect refresh, sign-out — so switching
  never adds a history entry, and the query string and the hash are left exactly
  as they were. Only a bounded id (up to 128 ASCII letters, digits, `-`, `_`,
  `.` or `:`, percent-decoded) is accepted, and a dot segment or one of the
  app's own root paths (`/api`, `/assets`, `/sw.js`, `/manifest.webmanifest`,
  `/index.html`, the icons) names no session, so a pasted or malformed path is
  treated as no session; when the named session is gone, or none is left to
  select, the usual `planSelection` fallback runs and the URL is rewritten to
  the session actually shown, or the root path. A `popstate` listener sends
  browser back/forward through the same selection path. The hub server and
  `scripts/serve-dist.mjs` answer a `/<id>` path with the app shell (any query
  string ignored), and the service worker answers a navigation to it from the
  cached shell, so a deep link reloads offline. The URL carries only the session
  id: the bearer token stays in the cookie.
- **A "↓ New" button while scrolled up.** Only while the reader is scrolled up,
  a new item, or more text or output in one, raises a round button above the
  composer — output of a tool card higher up raises it too. It jumps to the
  bottom, and it also goes away when the reader scrolls down themselves or a
  prompt is sent. A height change alone never raises it, nor does the page's own
  notice about the connection or the selection (`createNewBelowState` in
  `src/lib/new-below.svelte.js`). A polite status line says "New messages below"
  with the button, for screen readers, and a focused button that goes away hands
  the focus to the transcript (`NewMessagesButton.svelte`).
- **A note under a slash command.** A prompt the session runs as a command —
  `!cmd` or `:!cmd` (the TUI treats both as the shell escape), or a first token
  of `/` plus a command-name word, the TUI's simple shape rule, so
  `/usr/bin is …` stays text — gets "Ran in the terminal; its output is not
  shown here yet." under it. The page cannot know the command registry or which
  commands start a turn (`/init` and `/grill-me` do, and their output streams
  here), so the note is added only when no turn began during the send and is
  dropped the moment a turn starts or a newer prompt is sent
  (`src/lib/command-note.js`).
- **Failed turn errors.** An `[error]` notice shows at once as the turn's error
  card ("Turn error: …", the marker stripped), and the page remembers for the
  rest of the turn that the error was shown, so a `turn_end` carrying an error —
  or the same `turn_end` replayed after a reconnect — adds no second card;
  without the notice the `turn_end` is the only report and shows the card
  itself. `turn_start` and a transcript reset clear that memory
  (`src/App.svelte`).
- **Noticing a new hub build.** Every hub HTTP response — API JSON, static and
  PWA assets, errors and the SSE stream head — carries `X-Hrdr-Version`
  (`HUB_BUILD_VERSION_HEADER`) with the hub's build identity: the crate version
  plus the git commit (`0.39.0+4f2a1c9`), so a rebuild of the same version is a
  new identity too. `hrdr hub` sets `HubServerConfig.build_version` from
  `CARGO_PKG_VERSION` and `HRDR_BUILD_COMMIT`; a hub that sets none reports
  `DEFAULT_HUB_BUILD_VERSION` (this crate's version and `+unknown`).
  `src/lib/hub-version.js` takes the first identity the hub reports to the page
  as its baseline and compares every later `/api/auth`, `/api/sessions`, command
  and stream response against it; a different one raises a banner above the
  topbar (`#hub-update-banner`) naming the baseline and the newest build, with a
  Reload button (`#hub-update-reload`). The banner prints those two identities
  short — the version whole, the commit cut to `HUB_BANNER_COMMIT_CHARS`
  characters (`0.39.0+4f2a1c9 → 0.40.0+9b7e3d1`) — so the sentence fits a phone
  screen; the header, the comparison and the tracked state keep the exact
  strings, and a rebuild of one version still names both short forms. The banner
  stays raised and keeps naming the last build that differed from the baseline,
  because the tab keeps running the shell it loaded until it reloads; responses
  without the header (an older hub, or a proxy stripping it) raise nothing.
  Reload asks the service worker to update, bounded together with a new worker's
  activation by `HUB_RELOAD_SW_TIMEOUT_MS`, and then reloads the page, so the
  shell comes from the hub (the worker fetches it network-first) and the
  content-hashed assets are the new build's; a worker update that fails or
  stalls still reloads.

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

Protocol `HUB_PROTOCOL_VERSION = 7` carries `stream_epoch`/`seq` cursors so a
reconnecting client detects a restarted log and sends `Last-Event-ID`; event
uploads carry their own producer epoch/sequence and a `truncated` flag when a
field was bounded (`HUB_EVENT_TEXT_MAX_BYTES`, `HUB_EVENT_MAX_BYTES`), and child
sessions use `HubChildRegistration` / `ChildRegister` / `ChildRetire` /
`ChildSyncComplete`. The hub keeps a durable copy of what it holds under its
state directory ([Durable store](#durable-store)); no endpoint serves that copy
yet — the history API is [hub-tui-parity](plan/hub-tui-parity.md) Slice 8, and
the remaining gaps are in [durable history](backlog/hub-durable-history.md).

**A `Reset` is a transcript boundary.** A hub restart gives the session a new
`stream_epoch`, and `plan_stream_catch_up`
(`crates/hrdr-agent/src/hub/server/sse.rs`) answers a subscriber whose cursor
does not apply — an epoch mismatch, or a cursor ahead of the log under the same
epoch — with a `Reset` control followed by the new epoch's whole replay ring.
The page treats that as the boundary a session switch draws
(`resetTranscriptState` in `src/App.svelte`, with the cursor left as the control
frame set it): the render items, the shared core's transcript and view, the
entry and section maps, the pending core events, the queued prompts, the
error-card memory, the failed-turn note and the sent-prompt claims already drawn
all go, while a send still in flight keeps its claim. Page-local ask answers and
command notes go with it, and the replay states them as the hub sees them: a
replayed question closes as "Answered elsewhere" or "No longer open" rather than
"Answered here", and a replayed `user_message` for a prompt this page sent as a
command gets no command note — the same boundary a session switch draws. The one
place a card still comes back open is a ring whose last state is an unanswered
`ask_prompt` / `waiting_ask`, which an answer racing the restart can leave, with
no later `status_update`, turn boundary or newer question to close it. The
replay then folds through the core into an empty transcript, so a question, an
answer or an error card the restart repeats is drawn once — the core is the one
rule, with no second deduplication map beside it. The page keeps one notice for
the reset (`stream reset; replaying events …`), added after the clear, so a
`Reset` that arrives again replaces it instead of adding to it, and a `Gap`
notice belongs to the stream it was sent on and goes with it. What the ring no
longer holds is gone from the page: nothing reads the durable store back yet, so
the ring is still the only history the hub serves. A reconnect the hub can serve
from the cursor (`Last-Event-ID` inside the epoch) sends no `Reset` control
frame — at most a `Gap` notice when the ring evicted the prefix — so nothing is
cleared and the tail is appended to the transcript already on the page.

## Durable store

`hrdr hub` keeps a durable copy of what it holds — one session record and one
transcript per node session — under its **state directory**:

- `--state-dir <DIR>`, else `$HRDR_HUB_STATE_DIR`, else `[hub] state_dir`, else
  the XDG data dir (`$XDG_DATA_HOME/hrdr`). The path must be an absolute, real
  directory (not a link) the hub can write to; a relative path, a file, a
  symlink, a directory that is group- or world-writable, and one the hub cannot
  write to are all refused, before the hub accepts a connection. The CLI
  resolves a dir always, so a plain `hrdr hub` has the store on; a
  `HubServerConfig` built in code with `state_dir: None` stays memory-only.
- **Layout.** The per-node partition of
  [transcript-core](transcript-core.md#hub-state-directory):
  `<state-dir>/nodes/<node-partition>/sessions/<cwd-slug>/<sanitized-id>.json`
  (the session record) and `<sanitized-id>.jsonl` (the transcript). Nothing
  hub-only is written there; hub-only state belongs under `<state-dir>/hub/` and
  is still open.
- **The shared format, not a hub schema.** The session record is a
  `SessionState` snapshot written through the session store, and the transcript
  is the append-only `.jsonl` a local session has, so a TUI reader
  (`Session::load_path`, `list_sessions_in`, `read_transcript`) reads the hub's
  tree. The snapshot carries the name, working directory, model and the hub
  session id in `hub_id`; the file stem is that id through `sanitize_name`,
  which caps it at 48 characters, so `hub_id` is where the full id is read from.
  A session that moves working directory leaves its snapshot under the old cwd
  removed, and its earlier transcript stays beside the cwd it was written in.
- **What is recorded.** A node's registration writes its snapshot (rewritten
  from the registration that changed it). Each accepted event is appended as the
  durable record it stands for: `user_message` → `steered`, `text_delta` →
  `text`, `reasoning_delta` → `reasoning`, `tool_start`/`tool_output`/
  `tool_end` → the tool records, `notice` → `notice` — the same split the PWA
  maps (`HUB_RECORDS` in `web/hub/src/lib/transcript-core-view.js`). Run state,
  ask prompts, the ask queue, turn markers and usage are session UI state and
  write no transcript line; a turn's end is the boundary a buffered delta line
  lands at. A notice the hub injects itself (the "N event(s) did not reach the
  hub" gap notice) is streamed and kept in the replay ring but not written to
  the transcript. Child sessions are not persisted yet
  ([hub-tui-parity](plan/hub-tui-parity.md) Slice 6).
- **Stamps.** Each line carries the hub's own stream sequence and time as its
  canonical `(seq, at_ms)`. A restarted hub's stream counts from 1 again while
  the same `.jsonl` is appended to, so line stamps continue above the highest
  sequence the file already holds: no sequence repeats within one transcript.
- **Writes never block the stream.** Every write goes through one writer thread
  (`crates/hrdr-agent/src/hub/server/durable.rs`): node and HTTP paths queue a
  write, the thread performs it in acceptance order, and a storage failure is
  logged as a warning and dropped rather than stopping live streaming — as is a
  write that arrives while the queue is already at its cap
  (`HUB_DURABLE_QUEUE_CAPACITY`). Dropped writes are counted in
  `HubServerMetrics::durable_writes_dropped`. The queue drains and the open
  transcripts flush when the server shuts down.
- **Permissions.** The state dir the hub creates is owner-only (`0700` on Unix),
  as is the session's own `<cwd-slug>` folder (the transcript writer tightens it
  when it opens the file); the `.json` and `.jsonl` are `0600`. The partition
  folders above the session's folder (`nodes/`, the partition, `sessions/`) and
  a `<cwd-slug>` folder created before a record lands are created at the process
  umask, so what other local users can see of them depends on the state dir's
  own mode: under a `0700` state dir they are unreachable, while a `0755` state
  dir the operator supplied leaves `nodes/`, the partition, `sessions/` and the
  folder names (never the `0600` files' contents) listable. An existing state
  directory is used as its owner left it, except that one that is group- or
  world-writable is refused — so under `umask 0002` the default
  `~/.local/share/hrdr` can be `0775` (the session and model-usage stores create
  it at the umask; the usage ledger and trust store create it owner-only), and
  `hrdr hub` refuses such a state dir until it is `chmod 700` or a `--state-dir`
  of the hub's own is given. On Windows no ACL is set: the guarantee is only
  what the containing directory inherits, which is per-user under a per-user
  data dir and is the caller's own policy for a `--state-dir` elsewhere.
- **Not yet.** Nothing reads the store back: the history/state/list API is Slice
  8, reading persisted sessions at startup without a node reconnecting is
  [agent-seam](plan/agent-seam.md) slice 5.2, and retention bounds with the
  hub-only `<state-dir>/hub/` state (epochs, cursors, child records, metrics)
  are [hub-tui-parity](plan/hub-tui-parity.md) Slice 7's remainder. The writer
  keeps one open transcript per node session for the life of the process, with
  no eviction yet — retention has to close them. Two hubs sharing one state
  directory is unsupported: the hub is the only writer under its state
  directory.

## Hub identity, auth and commands

- **Collision-free session identity.** The node's authenticated Noise
  fingerprint and its local session slug are hashed into the hub session id
  (`derive_hub_session_id` in `crates/hrdr-agent/src/hub/server/config.rs`), so
  two machines with the same project/session slug do not overwrite each other;
  `machine` is display metadata only. Child sessions get derived `hc_<hex>` ids
  owned by their parent connection.
- **A conversation keeps one id on the hub.** A TUI session registers under its
  saved `hub_id` — or its session id when the file predates that field, so an
  old session keeps the id it has always had. A session with neither gets a
  fresh random `new-<hex>` id before its first registration (never the pid,
  which another process can take again), and the session id its first prompt
  mints never re-registers it under a second record: the page sees one session
  from connect to exit. `/clear` and `/new` drop the id, so the next
  conversation is a new session on the hub — twice in one process gives two
  different ids — and a fork starts with one of its own; `/resume` takes the
  loaded session's. A session file copied by hand keeps the hub id, so the copy
  and the original share one entry when both are open on one machine. The
  conversation left behind keeps its last registration and goes offline as it
  stands.
- **Node auth is fail-closed.** `HubServerConfig.allowed_node_fingerprints` is a
  `HashSet`; an empty allowlist rejects every node, and `hrdr hub` refuses to
  start with no allowed nodes. Add keys with `--allow-node <KEY|FINGERPRINT>`,
  paired `[[peers]]` entries carrying both public keys, or
  `hrdr hub --print-node` (prints the node's install/Noise public keys and Noise
  fingerprint plus the example allow command).
- **HTTP auth.** Bearer and Tailscale modes are explicit. Non-loopback cleartext
  bearer HTTP is refused unless `--allow-insecure-http` is passed; Tailscale
  mode requires a pinned `--tailscale-user` or the explicit
  `--allow-any-tailscale-user` opt-in, and refuses non-loopback binds unless
  reached through `tailscale serve`. Query-string `?token=` authentication is
  rejected with a clear error; clients use `Authorization: Bearer` (the PWA
  streams with header-authenticated `fetch`), so tokens stay out of URLs and
  proxy logs. A generated bearer token is shown once at startup; prefer
  `--token-file` or `HRDR_HUB_TOKEN` to keep it across restarts. `--token` warns
  that it exposes the token in process listings and shell history, and
  permissive token-file modes warn.
- **The PWA remembers a bearer login in a cookie.** The token is stored in the
  `hrdr_hub_token` cookie (URL-encoded, `Path=/`, `Max-Age`
  `AUTH_COOKIE_MAX_AGE_SECS` of 30 days, `SameSite=Strict`, and `Secure` only on
  an HTTPS page so a loopback HTTP hub keeps working; see
  `src/lib/auth-cookie.js`), so a new tab or an installed-app start stays signed
  in. The cookie is readable by the page's own JavaScript and never
  authenticates a request: API and SSE calls still send `Authorization: Bearer`
  from the token the page read at startup, and the hub ignores cookies. The
  browser does still send the cookie in `Cookie` headers on every same-origin
  request (API and SSE included), so a front proxy can log it like any cookie
  even though the bearer token stays out of URLs. Sign out, a 401 rejecting the
  token, and switching to Tailscale mode clear the cookie (along with the legacy
  `sessionStorage` key, whose token is migrated once); a rejected token surfaces
  the login prompt instead of lingering. On a shared device the persisted cookie
  keeps the hub signed in until Sign out or expiry.
- **Commands and capabilities.** `HubCommand` is `Prompt`, `Cancel` and
  `AskReply`; per-session `HubCapabilities` are enforced server-side before
  dispatch. Remote `Cancel` stops the active model turn, discards queued user
  input without restoring it to the local composer, keeps special deliveries
  (peers, tool reports, harness notes, orchestrator instructions) queued, drops
  queued commands, cancels a running `!` user-shell command and stops a failed
  turn from being tried again. The notice it answers with names each, including
  `kept N queued message(s)` for specials left queued. There is no guardrail
  approval endpoint or PWA approval bar; approvals flow through the `ask` path
  (`AskPrompt`/`AskReply`). The server caps connected sessions and children,
  times out idle node connections (`node_idle_timeout`), and bounds event
  fields/frames/queues.
- **A failed turn that waits.** While a
  [failed turn waits](providers.md#starting-a-failed-turn-again), the session's
  idle `StatusUpdate` has a `detail` such as
  `failed turn: next try 14:32 (UTC+08:00)`. The page shows it under the title
  of the open session, with a "Don't retry" button that sends `Cancel`. That
  lets go of the turn also when the timer has given up or a key is missing, so
  that a later switch of the model does not start it, and it stops a `!` command
  that runs meanwhile. It goes by the first words
  (`HUB_FAILED_TURN_NOTE_PREFIX`), a stopgap: hub and node refuse fields and
  states they do not know, so a field of its own has to wait for the next
  protocol version. Hence the session list and `/api/sessions` do not have it. A
  session says its status on every connect, and what it said last is sent again
  on the next frame the TUI draws after the link comes back, so the note reaches
  a restarted hub on that first frame.
- **Deployment.** `hrdr hub` prints its node/HTTP addresses, auth summary,
  allowed-node count and a concrete `[hub]` client config block. Pass
  `--node-listen-addr` / `--http-listen-addr` (the older `--listen` /
  `--http-listen` flags remain aliases), `--advertise-addr <HOST[:PORT]>` or
  `HRDR_HUB_ADVERTISE_ADDR` to replace the placeholder with an address nodes can
  reach; an unspecified bind without an advertise address warns, and a loopback
  advertise address notes local-only reachability. Paired peers and the hub
  server's own listen/advertise/token-file/auth settings are loaded from the
  agent config's `[hub]` table with flag over `HRDR_HUB_*` environment over file
  precedence ([configuration.md](configuration.md#hub-server-configuration));
  `[hub] addr` and `HRDR_HUB_ADDR` are validated as `host:port` (IPv6
  bracketed). SIGINT and SIGTERM shut down gracefully, and the server logs
  connections and requests. The bearer token is shell-equivalent local control,
  so treat the hub's HTTP surface as admin access and use `tailscale serve`/TLS
  for remote access.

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
- **No hub history endpoint yet.** The hub writes what it holds to its state dir
  ([Durable store](#durable-store)) but nothing reads it back: the history/
  state/list API, restart recovery and backfill are open work in
  [hub-tui-parity](plan/hub-tui-parity.md) Slices 7–10 and the
  [durable history item](backlog/hub-durable-history.md), so a reopened PWA
  still sees only what the in-memory replay ring holds.
- **Headless `hrdr run` sessions do not connect to the hub.** `hrdr run` stays
  ephemeral and unregistered; hub visibility comes from host processes running a
  hub node client ([agent-seam](plan/agent-seam.md)).
- **An update made while the PWA boots offline shows no banner.** The PWA's
  baseline is the first `X-Hrdr-Version` the hub reports to the tab, not the
  build its shell came from ([PWA stack](#pwa-stack)). A tab that boots from the
  service worker's cached shell while the hub is unreachable stays on the old
  shell; once the hub answers again, its (new) identity becomes the baseline, so
  the banner never appears and the page has to be reloaded by hand.
