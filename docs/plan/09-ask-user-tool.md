# 09 — `ask`: a user-facing question with options

Status: **planned** (2026-12-12). Nothing implemented.

The main-agent half stands on its own; a sub-agent's ask needs the child→parent
direction of plan 01 (shipped; `crates/hrdr-agent/src/seam.rs`).

## Goal

One tool the model can call to put a question with a few options in front of the
user and wait for the answer, instead of guessing or ending the turn to ask in
prose.

## Decisions (owner, 2026-12-12)

- **The tool is `ask`, main-agent only.** Parameters: `question` (string,
  required) and `options` (array of 2–`max_ask_options` strings, 9 at most). The
  TUI appends a fixed final option, **"Chat about this"**, that the model never
  supplies.
- **What the model gets back** is the chosen option's index and text. The fixed
  last option returns "the user wants to talk about this" with the question
  echoed, so the model answers in chat instead of acting.
- **No tool deadline.** `AskTool::timeout_secs()` is `None`, like `shell`: a
  user thinking for five minutes must not get a "timed out and was cancelled"
  error. Esc or the page's `[X]` is how a pending ask ends without an answer. A
  **killed** turn (Ctrl+C, quit) never delivers an answer to the model: the
  aborted turn's tool batch is never awaited, so the model is told the call was
  interrupted by the next turn's dangling-call repair, not that the user
  cancelled. A **flushed** turn (Ctrl+Enter, `Park`) does deliver it, as a
  background result — see "Composing, cancelling, flushing".
- **A full-page modal** through the existing `modal_frame` machinery (the
  `NoticePopup`-style page with the clickable `[X]`): the question wrapped,
  options as clickable rows, Up/Down plus Enter, number keys, the same
  ASCII/glyph pass as every other page, and the hover state the backlog's
  clickable-row item adds.
- **The page owns every key while it is open.** It handles Up/Down, Enter and,
  while the composer is **empty**, the digits `1`–`9`; every unmodified
  printable character — letters, punctuation, a digit once there is text,
  **Space**, `j`/`k` — is fed to the editor, as are the editor's editing and
  navigation keys (Backspace, Delete, Left, Right, Home, End), so the composer
  stays genuinely typeable rather than merely letter-typeable; its own exits are
  Esc (cancel the ask), Ctrl+C (end the turn) and Ctrl+Q (quit); what is
  swallowed with `Action::None` is the rest — the chords that would otherwise
  reach a covered page below (`Ctrl+Enter`, `Ctrl+S`, …), never a printable or
  an editing key. The branch returns in all of those cases, so **nothing falls
  through** to the rest of `on_key` — a page the ask is covering never sees a
  key. Enter picks only while the composer is empty; otherwise it goes to the
  editor — a newline in the plain engine and in vim Insert, where vim Normal
  mode's Enter is the engine's send key — and never submits, because the branch
  returns before `editor.wants_submit` is consulted. Ctrl+Enter is swallowed, so
  it cannot flush the turn out from under the question.
- **Sub-agents do not get the tool** — not in their tool set, like the jail
  lists. Questions go through the messaging seam's child→parent direction (plan
  01, shipped; `crates/hrdr-agent/src/seam.rs`) once sub-agent peer tools land;
  until then a delegated prompt says to put the question in the report and end
  the turn. **No parent↔child ask/answer tool pair**; that would duplicate the
  seam.
- **No interactive user** (headless `run`, `models`, a manually started detached
  turn) returns "no interactive user — ask in your report instead" immediately,
  and the fixed last option is not offered there.
- **An unanswered ask does not survive a restart.** The tool call is gone; the
  saved session marks it unanswered, so the restored transcript shows it settled
  rather than pending — carrying the restart reason only when the snapshot was
  written mid-turn (see Persistence).
- **Config:** an enable switch and a maximum options cap, named per
  `AGENTS.md`'s Naming section (flat `snake_case` key, `HRDR_` variable, no flag
  unless it belongs on `hrdr`). The cap's hard ceiling is 9, because the page
  has nine number keys.
- **Discoverability:** the tool is listed in `/tools` (automatic from the
  registry) and named in the README's tool-set bullet. See "Discoverability"
  below for why `/help` is not the tool list.

## What exists today (verified 2026-12-12)

- **The tool surface.** `Tool` (`crates/hrdr-tools/src/lib.rs`: `name`,
  `description`, `parameters`, `read_only`, `concurrent`, `repeatable`,
  `detachable`, `wraps_own_output`, `output_source`, `timeout_secs`, `execute`)
  and `ToolRegistry` (`with_defaults`, `register`, `retain_only`,
  `drop_jail_only_tools`, `cap_to_jail_set`, `read_only_names`, `defs`,
  `execute`).
- **Every call runs under a deadline.** `Tool::timeout_secs` defaults to
  `Some(DEFAULT_TOOL_TIMEOUT_SECS)` (`crates/hrdr-tools/src/tools/mod.rs`), and
  `hrdr-tools/src/lib.rs`'s `ToolRegistry::execute` wraps the call in
  `tokio::time::timeout` with a budget from `call_timeout_secs` and
  `floored_timeout_secs`; expiry is a hard
  `Err("… timed out after Ns and was cancelled")`. `run_tool_batch` (in
  `crates/hrdr-agent/src/turn_loop.rs`) is what spawns one task per call; the
  deadline is enforced inside `execute`. `shell` is the one tool that reports
  `None` and manages its own deadline (`crates/hrdr-tools/src/tools/shell.rs`).
  The trait doc's "Only `shell` does that" sentence (`Tool::timeout_secs` in
  `crates/hrdr-tools/src/lib.rs`) is what widens to `shell` and `ask`. The
  deadline-advertisement test is **not** widened: it loops
  `ToolRegistry::with_defaults()` (same file), where `ask` never appears — the
  tool is registered in `Agent::new` — and the `timeout_secs` property is added
  by `timed_parameters()`, not `parameters()`, and only when the deadline is
  `Some`, so that test can say nothing about `ask`.
- **The untrusted-content envelope.** `ToolRegistry::execute` wraps a result
  whenever `ctx.sandbox.wrap_tool_results` is on (`jail` always, or the
  `wrap_tool_results` config outside it) **unless** the tool overrides
  `wraps_own_output()`. `shell` overrides it to `true`; the default is `false`.
- **`ToolContext` is cloned per call, not per round.** `run_tool_batch` does
  `let mut ctx = self.ctx.clone()` once per call (to attach that call's stream
  and id), so a new optional handle on the context is visible to every call.
- **Registration is both central and post-construction.** `Agent::new` builds
  `ToolRegistry::with_defaults()` and registers the extra built-ins; a frontend
  can add a tool afterwards with `Agent::register_tool`, which refuses a
  delegated agent, a read-only agent, `SandboxMode::Jail`, and an explicit
  `allowed_tools` list that omits the name.
  `crates/hrdr-tui/src/app/session_name.rs` is the working precedent:
  `register_tools` gives the interactive main agent `rename_session` only.
- **Sub-agent scoping** happens in `Agent::new` after registration:
  `retain_only` for an explicit allow-list or for `read_only_names`, then
  `cap_to_jail_set` or `drop_jail_only_tools` last, because that one is a
  boundary rather than a preference. `subagent_base_config` sets
  `delegated: true`, and `Agent::register_tool` refuses a delegated agent
  outright.
- **The page machinery.** `modal_frame` in `crates/hrdr-tui/src/ui.rs` draws the
  full-page surface, title row and clickable `[X]` (`CLOSE_MARK`), returning the
  content rect and the close `HitRect`, or **`None` when the page is too small
  to lay out** (`inner.height < 2 || inner.width < 6`); `draw_notice_popup` is
  the text page on top of it and propagates that `None` with `?`. `App`'s
  `modal_close` is the published close rect, and `ui::draw`'s modal dispatch
  fills it (`app.modal_close = if let Some(...) … else { … None }`).
  `App::row_hits`/`tool_hits` hold click targets cleared by
  `App::clear_transcript_hits`; `HitRect` is the renderer-agnostic rectangle.
  `ui::draw` ends with `crate::glyphs::sanitize`, so any new page inherits the
  ASCII/glyph and colour pass.
- **There is no hover state yet.** The backlog's "Every clickable row/segment
  needs a hover state" item describes `row_hits`, `modal_close` and the planned
  `hover: Option<(u16, u16)>` in `App`; the ask rows must publish the same kind
  of rect so that item covers them when it lands.
- **`AskScreen` / `trust_prompt` is not reusable.**
  `crates/hrdr-tui/src/trust_prompt.rs` paints its own `Terminal`, enters the
  alternate screen and owns raw mode, all before a session exists; `ask_trust`
  runs ahead of the TUI. The `ask` tool runs inside a session, so its page
  belongs in `ui::draw` on `modal_frame`, not in `trust_prompt`.
- **Input routing.** `App::on_key` gives each open modal every key
  (`model_selector_key`, `session_selector_key`, `theme_selector_key`,
  `effort_selector_key`, `command_selector_key`, `login_modal_key`, `popup_key`)
  before the editor, then intercepts Ctrl+Enter as `Action::Flush`, and only
  after that does the completion popup get its Enter accept. The editor's own
  submit decision is `editor.wants_submit(&ekey)` → `submit_input`. That is
  Enter-as-send in vim Normal mode and in the plain engine (minus the newline
  gestures); vim Insert turns Enter into a newline. `App::modal_owns_page` keeps
  clicks on a page away from the transcript, and `click_transcript` returns
  immediately under it — so a clickable page has to hit-test its own rects
  earlier, in `on_mouse`. The `[X]` click synthesises Esc through `on_key`.
- **Turn aborts.** `App::cancel_turn` (kill-only, behind Esc/Ctrl+C through
  `cancel_in_flight`) and `App::interrupt_and_flush` (park-then-flush,
  `ParkIntent::Park`) are the two exits a pending question has to cope with.
  Both go through `abort_in_flight_turn`, which aborts the turn task and never
  sends `TurnMsg::Done` — so `Done` cannot be the thing that settles a killed
  turn. A non-detachable call is waited out via `ctx.park_waitouts`, which
  `interrupt_and_flush` awaits (`park_waitouts.wait()`). The turn's tool handles
  are not owned by `abort_in_flight_turn`: `run_tool_batch` holds them in
  `ToolBatchGuard` (`crates/hrdr-agent/src/turn_loop.rs`), whose `Drop` reads
  the park intent the frontend set before the abort. Under `ParkIntent::Kill` it
  aborts every still-running handle — the race the queue prune protects against,
  since a call that had only just started can land its request after the drain;
  under `ParkIntent::Park` it parks a detachable call and leaves a
  non-detachable one running and counted in `ParkWaitOuts`, which is what the
  flush loop's wait depends on. A tool task can therefore still be running after
  `abort_in_flight_turn` has drained anything: under `Kill` its request may be
  pushed onto a receiver that dies with the abort, and under `Park` a
  non-detachable call it keeps running holds a live one — which is what the
  flush loop's drain-and-wait is for. `ParkWaitOuts::wait` in
  `crates/hrdr-tools/src/lib.rs` is the wake shape any analogous wait must copy:
  it creates and `enable`s the `Notified` **before** reading the count, because
  `notify_waiters` stores no permit for a waiter that has not registered yet.
- **Persistence.** A dangling tool call comes back from `Session::restored`
  (`crates/hrdr-agent/src/session.rs`) through
  `repair_dangling_tool_calls_with_reason` with `RESTART_TOOL_RESULT`, and the
  transcript entry is settled by `settle_restored_entries_with_reason` — but
  only when the saved snapshot had `turn_in_progress: true`. An exit that
  cancelled the turn first (Ctrl+Q/Ctrl+C → `request_quit` → `cancel_turn` →
  `clear_turn_in_progress` → graceful save) leaves the marker false, so
  `restored` takes the other branch: `settle_restored_entries` with no reason,
  and the next turn's opening `repair_dangling_tool_calls` reports
  `[interrupted]`. Nothing resumes the call either way.
- **Discoverability.** `/help` is `HELP_GROUPS` + `help_body_for`
  (`crates/hrdr-app/src/lib.rs`), which lists **slash commands**, not model
  tools. The registered tool set is what `/tools` prints (`dispatch.rs`'s
  `"tools"` arm over `Agent::tools()`), and the README's "Design" section names
  the tool set in prose. There is no README tool table today.
- **Config shape.** `AgentConfig` (`crates/hrdr-agent/src/config.rs`) holds the
  tool switches beside their neighbours. The three booleans are plain `true`
  literals in `Default` (`subagents: true`, `memory: true`,
  `session_messaging: true` — no `DEFAULT_*` constant). A ceiling is `max_*`
  with a `DEFAULT_MAX_*` constant (`max_readonly_subagents`,
  `DEFAULT_MAX_READONLY_SUBAGENTS`). Every env var is a row in `ENV_SETTERS`
  (`HRDR_SUBAGENTS`, `HRDR_MEMORY`), and every config-file key also needs a
  `FileConfig` field and an apply arm (as `max_readonly_subagents` has).
- **The frontend's channels.** `App::new` builds the agent (`Agent::new`), then
  calls `messaging.register_tools(&mut agent)` and
  `session_name::register_tools`, and **only then** creates the `TurnMsg`
  channel (`let (tx, rx) = mpsc::channel(TUI_EVENT_CAP)`) and stores it in
  `App.rx`; `tui::run_loop` takes it out once. So anything that needs the
  `TurnMsg` sender (a bridge task) must be wired after that point, while
  anything that needs `&mut Agent` (a `set_ask_queue`) must be wired before the
  agent is moved into its `Mutex`.
- **Test harness.** `crates/hrdr-tui/src/app/e2e.rs` drives a real agent against
  an in-process mock endpoint: `Harness::submit`, `press`, `ctrl_enter`,
  `type_str`, `await_tool_start`, `pump` (which loops while the agent is running
  — an open ask keeps it running, so `pump` cannot be the wait), the `inject`
  helper, `click_at`, `MockReply::ToolCall { name, args }`.

## Design

### The tool

New `crates/hrdr-tools/src/tools/ask.rs`, declared as `pub(crate) mod ask;`
beside the other modules in `tools/mod.rs` and re-exported beside them in
`crates/hrdr-tools/src/lib.rs`'s `pub use tools::{…}` block, which is where a
tool type becomes public; register it in `Agent::new` before the scoping block.

- `name` is `"ask"`. `description` says it is for a decision that blocks the
  work, that the user picks one option or chooses to chat, that it returns the
  chosen option, and that there is no interactive user in a headless run. Keep
  it short; the schema carries the shape.
- `AskTool { max_options: usize }`, constructed from `config.max_ask_options`
  and clamped once in the constructor to `MIN_ASK_OPTIONS..=MAX_ASK_OPTIONS`
  (2..=9); `DEFAULT_MAX_ASK_OPTIONS` (5), `MIN_ASK_OPTIONS` and
  `MAX_ASK_OPTIONS` live in `hrdr-tools` beside the tool. The clamp is what
  makes the number keys total: a cap of 20 renders `maxItems: 9` and rejects a
  10-option call, so no model option row is ever unnumbered.
- `parameters()` is a JSON Schema with `question` (string, required) and
  `options` (array of strings, `minItems: 2`, `maxItems: self.max_options`). The
  schema is advisory; `execute` validates too.
- `execute` trims the question, rejects an empty one, requires every option to
  be a non-empty string after trimming, and rejects an option count outside
  `2..=max_options` with a message naming both bounds and the count it got (the
  schema is not enforcement). The fixed last option is never part of the schema
  and never counted.
- `read_only()` is `true` — it observes the user, it mutates nothing — and
  `concurrent()` is `false`, so a batch cannot put two questions in front of the
  user at once and a read alongside one waits. `repeatable()` keeps the default:
  the `RepeatGuard` nudge is right for a model asking the same question a third
  time.
- **`timeout_secs()` is `None`.** Like `shell`, the tool owns its own ending: a
  question the user is still reading is not a wedged call. This is the only way
  a pending ask is not killed at `DEFAULT_TOOL_TIMEOUT_SECS`; the tool's future
  runs until the reply arrives, or until the turn is dropped and takes the
  future with it.
- **`wraps_own_output()` is `true`.** With `wrap_tool_results` on (every jail,
  or the config knob), the registry would otherwise envelope the answer as
  untrusted third-party content — and it is the user's own. The override is the
  documented way to opt a result out of the envelope, so the answer reaches the
  model as a plain tool result. Say so in the tool's doc comment, next to
  `shell`'s use of the same seam.
- Results, as the model reads them:
  - a choice: `the user chose option <n> of <m>: "<text>"` (1-based, the model's
    own numbering);
  - the fixed last option:
    `the user wants to talk about this. They did not pick an option — answer them in chat instead of acting. Question: "<question>"`;
  - Esc / `[X]`:
    `the user cancelled without answering. Do not assume an answer — ask in chat, or continue without it.`
    Returned as `Ok`, so the turn continues. On a killed turn the model never
    sees it — the aborted batch has nobody left to fold the result into the
    conversation — and the next turn's dangling-call repair reports the call as
    interrupted instead. On the flush path, where the turn is parked rather than
    killed, the same text does reach the model, as the wait-out's background
    result (see "Composing, cancelling, flushing");
  - no frontend: `Err("no interactive user — ask in your report instead")`, not
    an `Ok` that reads as an answer.

### The transport

The tool cannot return before the user answers, so it blocks on a one-shot while
the frontend paints the page.

- `hrdr-tools` defines the transport next to the tool:
  `AskRequest { question, options, reply: tokio::sync::oneshot::Sender<AskReply> }`,
  `AskReply`, and `AskQueue` (a cloneable handle over an unbounded sender of
  `AskRequest`). `AskReply` has exactly **three** variants —
  `Chosen { option, text }`, `ChatAboutIt`, `Cancelled`. The no-frontend case is
  not a fourth variant: it is the `Err` `execute` returns before anything is
  queued.
- `ToolContext` gains `pub ask: Option<AskQueue>` and `ToolContext::new` leaves
  it `None`. `Agent::set_ask_queue` sets it; nothing else does. A `ToolContext`
  built by a test or a harness therefore answers "no interactive user" by
  default, which is the honest default.
- `Agent::new` registers `AskTool` when `config.ask_user && !config.delegated`,
  before the read-only and jail scoping, so a read-only main agent keeps it (an
  ask mutates nothing) while a jailed main loses it to `cap_to_jail_set` like
  any tool outside `JAIL_TOOLS`. A delegated agent never gets it.
- **The request is App state, not the modal's, and not the wake's.** `App` owns
  `pending_asks: Arc<Mutex<VecDeque<AskRequest>>>` and a `tokio::sync::Notify`
  (`ask_arrived`) that the queue pushes pulse with **`notify_one()`**, never
  `notify_waiters()`: `notify_one` stores a permit when nobody is parked, so a
  pulse sent between a flush loop's cancel and its `select!` is consumed by the
  next wait instead of lost. `App::new` creates the ask channel
  (`mpsc::unbounded_channel`) and the agent's `set_ask_queue` **before** the
  agent moves into its `Mutex`; the bridge task is spawned **after** the
  `TurnMsg` channel exists, guarded by `tokio::runtime::Handle::try_current()`
  (the guard `Agent::new` already uses for its LSP pre-warm). The bridge
  receives each `AskRequest`, **pushes it into `pending_asks` and pulses
  `ask_arrived` before** sending `TurnMsg::Ask` (a unit wake, not the carrier)
  so the page is drawn. That order is the point: a request must be visible to
  the cancel paths even when the wake has not been processed yet —
  `interrupt_and_flush` suspends the event loop's `select!`, so a request
  carried only by a `TurnMsg` would arrive after the drain; the flush loop then
  waits on `park_waitouts` for a tool waiting on the queue and the TUI hangs,
  which is worse than the request merely never being answered.
- **A request whose tool is gone is not a question.** `AskRequest.reply` is a
  `oneshot::Sender`, and `is_closed()` reports that the receiver — the tool
  future — was dropped. The queue is pruned on every install
  (`pending_asks.retain(|r| !r.reply.is_closed())`) and again inside the abort
  drain, because a request can be pushed _after_ that drain: under `Kill` the
  turn's tool handles are aborted by `ToolBatchGuard`'s `Drop` when the aborted
  turn's future is dropped, not by `abort_in_flight_turn`, so a call that had
  just started can land its request in the queue with a dead receiver. Without
  the prune the next real ask would install the dead question instead of its
  own. A per-turn generation counter is the alternative — cancel every
  generation that has ended — but the prune needs no bookkeeping and `is_closed`
  is exact where a generation is an inference about ordering.

### The page

A new `crates/hrdr-tui/src/app/ask.rs` holds
`AskModal { question, options, selected }` — **no reply sender**: the request,
and its sender, stay in `App.pending_asks`, and the modal is built from the
front's question and options. `App` gains `ask: Option<AskModal>` and
`ask_hits: Vec<(HitRect, usize)>`. `TurnMsg::Ask` prunes closed requests, then
installs the modal when a turn is running and `pending_asks.front()` exists
(copying its question/options); a second request is queued behind the first,
never answered with a cancel. `ui::draw` gets `draw_ask_modal`, which uses
`modal_frame(..., "question", true)`, wraps the question, draws one row per
model option plus the fixed "Chat about this" row, returns the `[X]` rect, and
replaces `ask_hits` with each row's rect for this frame.

- Rows carry the selection caret and bold/colour, matching the trust prompt's
  menu and the selectors; the caret survives the glyph pass because `ui::draw`
  sanitizes the whole buffer last.
- Rows are numbered `1..=9`; Up/Down always move, digits select only while the
  composer is empty, and Enter picks. With the cap at 9 the fixed last row sits
  at position `m + 1`, so it has a number only when `m <= 8`; at `m = 9` it is
  chosen by arrow or click, like any row past the ninth. The hint line names the
  keys and says Esc cancels.
- **A too-small page stays answerable.** When `modal_frame` returns `None`,
  `draw_ask_modal` returns `None` with it (like `draw_notice_popup`), nothing is
  drawn, and `App.modal_close` stays `None` — but the request is still in
  `pending_asks`, so the sender is alive, Esc still cancels it through `on_key`,
  and digits/arrows/Enter still work on `selected`. The page reappears on the
  next frame that is large enough; the tool is never left without an answerer.
  **The ask arm is gated on `App::ask_open()`, not on the draw's `Some`**, so a
  too-small ask leaves the `else if` chain on the ask arm and paints nothing,
  rather than falling to the `/model` selector or notice popup it covers. That
  path also clears `ask_hits`: those rects belong to the frame that painted
  them, and a page that shrank below the layout floor would otherwise leave last
  frame's rows hit-testable over an unpainted page.
- `on_mouse` handles the `[X]` through the existing `modal_close` → Esc path,
  and hit-tests `ask_hits` for a left click inside the page. That hit-test
  belongs in `on_mouse`'s `Down(Left)` arm, before the selection setup and gated
  on the same open-page predicate the key branch uses — `self.ask.is_some()`
  **and** a non-empty queue, one helper both read (`App::ask_open`), so a
  `Some(ask)` left behind by a missed clear cannot swallow a click either.
  `click_transcript` cannot do the hit-test, because its first act is to return
  under `modal_owns_page()` and the ask page is one of those pages. `ask_hits`
  is replaced each painted frame, so the rect a click hits is the one that was
  painted; the abort drain and every cancel path clear it along with `App.ask`,
  and the too-small frame above clears it as well. `modal_owns_page` includes
  the ask page so clicks cannot reach the transcript under it.
- **The ask page outranks every other page, in paint and in keys.** The key
  branch goes ahead of the selectors and `popup_key` (see below), so the ask arm
  is the first one in `ui::draw`'s modal dispatch as well. That dispatch is an
  exclusive `else if` chain, so a page painted by a later arm while the ask owns
  the keys would leave the painted page and the key owner disagreeing. An ask
  arriving while a selector or a notice popup is open therefore takes the
  screen, and it takes every key with it: the branch returns however the key
  went (handled, fed to the editor, or swallowed), so the covered page never
  sees one. That is not cosmetic — the selectors sit below the ask branch and
  `selector_key` turns every non-Ctrl char into `push_char` on the fuzzy filter,
  so a fall-through would send a letter typed under an ask into an open `/model`
  selector's filter, leaving the composer empty and the list filtered. The
  covered page keeps its state and is painted again when the ask closes.
  Deferring the install until no page is open was the other option, and nothing
  would re-trigger it — `TurnMsg::Ask` is sent once.
- Long option text is truncated to the row width with `truncate_columns` (the
  helper `modal_frame` already uses); the question wraps.

### Composing, cancelling, flushing

- **The insertion point is exact.** `App::on_key` gets its ask branch before the
  selectors and `popup_key` — and therefore before the Ctrl+Enter intercept and
  the completion popup's Enter accept, matching the draw arm above. Being before
  Ctrl+Enter is what lets the branch swallow the chord; being before the
  completion popup is what stops an Enter that means "pick a row" from being
  eaten as "accept a completion"; being before the selectors is what keeps the
  painted page and the key owner the same one.
- The branch owns: Esc (cancel the front and show the next queued request, if
  any), Up/Down (move `selected`), `1`–`9` **only while the composer is empty**
  (select the matching row), Ctrl+Enter (return `Action::None`), Ctrl+C
  (`cancel_in_flight`, so the turn ends; the page skips the composer-clear step
  the chord takes outside it, so a draft stays in the box) and Ctrl+Q
  (`request_quit`), and Enter (empty composer: pick `selected`; otherwise feed
  the key to the editor and return `Action::None`). What the editor gets is
  every unmodified printable character — letters, punctuation, a digit once the
  composer is non-empty, **Space** — plus its editing and navigation keys
  (Backspace, Delete, Left, Right, Home, End); `j`/`k` are deliberately **not**
  the page's, as ordinary text, and stealing them is what "the composer stays
  typeable" rules out. **What is swallowed with `Action::None` is the rest** —
  the chords that would otherwise reach a covered page or the session beneath it
  (`Ctrl+Enter`, `Ctrl+S`, …), never a printable or an editing key — and the
  same return covers the editor feed above; a page with nothing beneath it could
  fall through, but this one has selectors and a notice popup beneath it, and a
  key that fell through would be theirs. Nothing after the branch runs, so the
  Ctrl+Enter intercept, the completion popup's Enter accept and the session
  chords below never see a key the page did not deliberately pass. An empty
  queue is "no page" as far as this branch is concerned: `App::ask_open` is
  `self.ask.is_some()` **and** a non-empty queue, and with either half false the
  branch is skipped and the key goes wherever it would without the page, so a
  `Some(ask)` left behind by a missed clear cannot swallow input.
- `abort_in_flight_turn` settles every queued request right after it aborts the
  turn — prune the closed ones, send `Cancelled` to the rest, whose receivers
  are normally still live at that instant (see the killed-turn note below) — and
  then clears `App.ask` and `ask_hits`. Clearing the page is not cosmetic: the
  ask page is in `modal_owns_page`, so a stale `App.ask` would go on owning the
  transcript, and the key branch would be indexing a queue that is now empty.
  `cancel_turn` and the first half of `interrupt_and_flush` both get this.
- `interrupt_and_flush` then keeps draining while it waits for the park
  wait-outs. Each turn of the loop prunes and cancels what is queued, registers
  its `Notified` before the cancel (or relies on `notify_one`'s stored permit)
  and re-checks the queue after registering, then waits for either
  `park_waitouts.wait()` or `ask_arrived.notified()`; it exits once
  `park_waitouts.is_empty()`. That loop is what settles a call that had not
  started when the turn was aborted and only sends its request afterwards — the
  case a single drain before the wait would miss. The registration is not
  optional: the loop runs inside
  `Action::Flush => app.interrupt_and_flush().await`
  (`crates/hrdr-tui/src/tui.rs`), so the event loop's `select!` is suspended,
  and a pulse sent with `notify_waiters` between the cancel and the wait is lost
  — the loop then waits on `park_waitouts` for a tool that is waiting on the
  queue, which hangs the TUI.
- `TurnMsg::Done` (on the non-stale path) prunes and cancels anything still
  queued and clears the page the same way, so a request whose turn ended without
  an abort cannot sit there. It is not the mechanism for an aborted turn:
  `abort_in_flight_turn` never sends `Done`, and the abort path does the
  draining itself.
- **A killed turn delivers no answer to the model.** `cancel_turn` calls
  `abort_in_flight_turn`, which calls `JoinHandle::abort` on the turn task — a
  request to the runtime, not a synchronous drop. The turn's future goes away
  later, and the tool handles with it are aborted only when `ToolBatchGuard`'s
  `Drop` runs after that. At the instant the drain runs, then, a queued ask's
  receiver is normally still alive: the drain **does** send `Cancelled`, the
  tool **does** return the cancelled `Ok`, and that result is simply never read,
  because the batch that would have folded it into the conversation was aborted.
  The model learns of the call only from the next turn's opening
  `repair_dangling_tool_calls_with_reason`, which answers it with
  `INTERRUPTED_TOOL_RESULT` (`[interrupted]`). **This is the `Kill` path only**
  (`cancel_turn`, behind Esc/Ctrl+C): the `Park` path below does put the
  cancelled text in front of the model, as a background result. The `is_closed`
  prune is a different guard, not a fallback for this case: it covers the call
  that had only just started and lands its request on a receiver the abort has
  since killed, where the sender dying unanswered keeps the queue clean and the
  next real ask installable — nothing delivers a result there, because no tool
  is left to read one.
- **A flushed turn delivers the cancelled reply as a background result, and that
  is the design — not a leak.** `interrupt_and_flush` stores `ParkIntent::Park`
  before the abort, so `ToolBatchGuard::drop` leaves a non-detachable call
  running and hands it to `wait_out_tool_call` instead of killing it. That path
  pushes a `BackgroundKind::Tool` entry carrying the call's `tool_id` (and no
  `cancel_notify`) and spawns a watcher that writes the tool's text into
  `entry.result` when it finishes. The flush loop's own drain sends the queued
  ask its `Cancelled`, so it returns promptly with the cancelled `Ok` — and the
  text now has an owner: the next turn's
  `repair_dangling_tool_calls_with_reason` finds the parked entry and answers
  the call with
  `[moved to background task #N — its result will arrive when it finishes]`, and
  the `drain_background` that follows folds the text in as
  `[Background task #N (ask) finished — its result:]\n` with the cancelled
  wording. The model reads "the user cancelled without answering" as a
  background result, which is exactly what happened, and the call it is the
  answer to is named by both messages. Slice 2 pins it with an e2e case. Marking
  the wait-out `cancelled` instead was the other option and is worse:
  `wait_out_tool_call` drops the `ParkSpec`'s `cancel` notify, so cancelling one
  means giving the wait-out path a cancel notify and a second way for its
  watcher to end, and a cancelled entry's result is never delivered — which
  would leave the repair's "its result will arrive when it finishes" promising
  something that never comes. The delivery is the honest one, and it needs no
  new mechanism. The window is narrow but real, because the page swallows
  Ctrl+Enter while it is open: the bridge pushes the request into `pending_asks`
  **before** it sends `TurnMsg::Ask`, so between those two moments `ask_open` is
  false while a tool is already blocked on the queue, and a Ctrl+Enter flush on
  a typed steer parks that call. Once the page is installed the chord is gone
  and this cannot happen; Esc on the page is the ordinary cancel.

### Headless and delegated

`hrdr run` and any other main agent built without the TUI never call
`set_ask_queue`, so `AskTool::execute` takes the `ask == None` path and refuses
immediately. `hrdr models` builds no agent at all. A sub-agent has no `ask` in
its registry (`config.delegated` skips registration, and `Agent::register_tool`
refuses a delegated agent anyway), so the model cannot call it; its prompt gains
one line in `crates/hrdr-agent/src/templates/subagent.md` saying to put a
blocking question in the report and end the turn until the messaging seam
carries it.

### Persistence

An ask is an ordinary tool call in the session snapshot. When the snapshot was
written mid-turn — a crash, a kill, anything that left `turn_in_progress: true`
— the next `Session::restored` repairs the dangling call through
`repair_dangling_tool_calls_with_reason` with `RESTART_TOOL_RESULT` and settles
the transcript entry with `settle_restored_entries_with_reason`, so both the
model's history and the visible transcript carry "(this call never returned —
the harness was restarted while it was running)". A clean exit is the other
branch: `request_quit` cancels the turn first (`cancel_turn` →
`clear_turn_in_progress`), the save is graceful, and the marker is false — so
`restored` settles the entry through `settle_restored_entries` with no reason,
and the model instead sees the next turn's opening `repair_dangling_tool_calls`
reason, `[interrupted]`. Neither path resumes the call: the frontend that could
answer is gone.

### Config

Two keys on `AgentConfig`, no CLI flag (matching `subagents` and `memory`):

- `ask_user: bool`, default `true` (`DEFAULT_ASK_USER` in `hrdr-agent`'s
  config), `$HRDR_ASK_USER` — the enable switch. `false` leaves the tool out
  entirely. The neighbouring booleans are bare `true` literals; this one gets a
  named constant because it is a new key with a name to point at.
- `max_ask_options: usize`, `$HRDR_MAX_ASK_OPTIONS`, default
  `DEFAULT_MAX_ASK_OPTIONS` (5) — the ceiling for `options`, rendered into the
  schema's `maxItems` and enforced by `execute`, and clamped to `2..=9` by
  `AskTool`. The constant lives in `hrdr-tools` beside the tool and is what the
  config default uses, so the tool and the config cannot drift. A cap below 2 is
  clamped to 2 (a cap that rejects every legal call is a broken config, not a
  choice); above 9 it is clamped to 9, the number-key ceiling.

Both need a `FileConfig` field and apply arm alongside the `ENV_SETTERS` rows,
and go in the README config reference beside the other tool switches.

### Discoverability

`ask` appears in `/tools` automatically through `Tool::description`, and in the
system prompt's tool list through the registry. The README's "Design" tool-set
bullet gains `ask` with the one-line "when their decision blocks you" reason.

Note for the record: `/help` lists slash commands (`HELP_GROUPS`), not model
tools, and there is no README tool table. Naming `ask` in `/help` would mean
adding an `/ask` slash command, which duplicates the tool and is not part of
this plan; the plan puts it where the tool list actually lives (`/tools`, the
system prompt, and the README bullet).

### What this does not build

- No `/ask` slash command, and no parent↔child ask/answer tool pair.
- No hover implementation: the rows publish hit rects so the backlog's hover
  item covers them; hover itself lands with that item.
- No resume of a pending question after a restart.
- No history or "remember this answer" for a question; the answer reaches the
  conversation as the tool result and nowhere else.

## Slices

Each slice is one coder-sized change with disjoint files, in build order. Every
round runs the light gate (the formatter on touched files, plus clippy and the
tests scoped to the touched crates). The slice is not done until the **full
gate** is green on its final tree:

- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`
- `cargo build --locked -p hrdr`
- `cargo nextest run --workspace --all-features --locked --no-fail-fast`
- `cargo test --workspace --doc --all-features --locked`

### 1 — The tool, its transport and its config

Files: `crates/hrdr-tools/src/tools/ask.rs`,
`crates/hrdr-tools/src/tools/mod.rs` (`pub(crate) mod ask;` and the cap
constants), `crates/hrdr-tools/src/lib.rs` (the `pub use tools::{…}` re-export,
`ToolContext::ask`, the `timeout_secs` doc's "Only `shell`" sentence),
`crates/hrdr-agent/src/config.rs`, `crates/hrdr-agent/src/agent_impl.rs`
(`AskTool` registration, `Agent::set_ask_queue`),
`crates/hrdr-agent/src/templates/subagent.md`.

Done when:

- unit tests reject 1 and 6 options (the default cap is 5) with a message naming
  both bounds, accept 2 and the cap, and reject an empty question/option;
- a configured cap of 20 is clamped: `parameters()` reports `maxItems: 9` and a
  10-option call is rejected;
- `AskTool` executed with a `ToolContext` that has no queue answers "no
  interactive user" and the call is an error, not an answer;
- `AskTool::timeout_secs()` is `None`, and a call holding a real
  `ToolRegistry::execute` under paused time past `DEFAULT_TOOL_TIMEOUT_SECS` is
  still pending — the deadline does not cut a pending ask. Answer it and it
  returns the choice, so the check cannot pass by doing nothing;
- `wraps_own_output()` is `true`: with a context whose sandbox has
  `wrap_tool_results` on, the answer arrives without an `<untrusted-content`
  envelope;
- a `subagent_base_config` agent's `tools()` contains no `ask`, and a main
  agent's does; `ask_user = false` removes it;
- the registered main agent's `ask` definition advertises **no** `timeout_secs`
  property — `parameters()` never adds one, and `timed_parameters()` (which
  `to_def` advertises) returns the schema untouched when `timeout_secs()` is
  `None`; checked on `Agent::new`'s registry, because
  `ToolRegistry::with_defaults()` does not contain `ask` and the defaults-wide
  advertisement test loops that registry; this is the only coverage the `None`
  deadline can have;
- restoring a session whose snapshot holds an unanswered `ask` call answers it
  with `RESTART_TOOL_RESULT` and leaves it unanswered in the transcript — the
  fixture must be a mid-turn snapshot (`turn_in_progress: true`), because
  `restored` only takes that branch when the marker is set;
- the reply strings carry the option index and text, and the last-option reply
  echoes the question.

### 2 — The TUI page and the answer path

Files: `crates/hrdr-tui/src/app/ask.rs` (new), `crates/hrdr-tui/src/app.rs`
(`pending_asks`, `ask_arrived`, `ask`, `ask_open`, `ask_hits`, `TurnMsg::Ask`,
channel + bridge in `App::new`, `set_ask_queue` call, `on_turn_msg`, `on_key`,
`on_mouse`, `modal_owns_page`, `abort_in_flight_turn` / `interrupt_and_flush`),
`crates/hrdr-tui/src/ui.rs` (`draw_ask_modal` + dispatch arm),
`crates/hrdr-tui/src/app/e2e.rs` (an `await_ask` helper that drains until the
page is visible, because `pump` waits for an idle agent and an open ask never
idles).

Done when e2e tests show, against a `MockReply::ToolCall { name: "ask", … }`
followed by a text reply:

- the question and every option render, including the fixed last row;
- a number key picks (with the composer empty), arrows plus Enter pick, and a
  click on a row picks;
- a digit typed into a non-empty composer stays in the composer instead of
  selecting a row, and typing a message while the page is open leaves it there;
- the fixed last row's tool result says the user wants to talk about this with
  the question echoed, and the next request's body carries it;
- Esc returns the cancelled result and the turn runs to its text reply; a click
  on `[X]` does the same;
- Enter does not submit a message, Ctrl+Enter returns `Action::None` (not
  `Action::Flush`) while the page is open, and a key the page does not own stops
  at the page: with a `/model` selector open beneath the ask, typing a letter
  leaves the selector's filter unchanged and puts the letter in the composer,
  submitting nothing, and Ctrl+S neither stashes the draft nor pops one —
  nothing falls through to the page below or to the session chords;
- Ctrl+C while the ask is open ends the turn. The case asserts what is
  observable — the queue drained (empty), `App.ask == None`, and the agent idle,
  under a timeout so a hang fails the test — and then, once a second turn has
  been submitted, that its request body carries `[interrupted]` for the ask
  call: the drain's `Cancelled` reached a tool whose result the aborted batch
  never read, so the model learns of the call only from the opening repair, not
  as a user cancel;
- a flush that parks the ask delivers the cancelled reply instead. The case
  calls `App::interrupt_and_flush` directly with a steer typed, because the page
  swallows the chord itself: the call is non-detachable, so `Park` waits it out,
  the drain's `Cancelled` settles it, and — once a second turn has been
  submitted — its request body answers the ask call with
  `[moved to background task #` rather than `[interrupted]`, with the cancelled
  text arriving afterwards as `[Background task #` + `(ask) finished` in a later
  request body. The assertions are on those two strings and on the ask call not
  being reported as interrupted;
- a page drawn into a too-small area draws nothing, publishes no row rects
  (`ask_hits` is empty, so a click there picks nothing), leaves the request
  answerable, and Esc cancels it;
- the tests do not use `Harness::submit`, and never wait on an open ask with
  `pump`: `submit` pumps while `app.running()`
  (`crates/hrdr-tui/src/app/e2e.rs`) and an open ask keeps the turn running.
  They drive `type_str` + `press(Enter)` (optionally after
  `await_tool_start("ask")`), wait with `await_ask`, answer, and only then pump.

### 3 — The user-facing surface

Files: `README.md` (tool-set bullet and the two config keys), `docs/backlog.md`
(delete the `ask` entry; leave the hover item alone), `docs/plan/00-index.md`
and this file (close out).

Done when:

- the README names `ask`, `ask_user` and `max_ask_options` where the other tool
  switches are documented;
- the backlog's `ask` entry is gone, with nothing of it left to re-read;
- the plan's remaining open questions are moved to the backlog (or resolved),
  the index line stops linking, and this file is deleted.

## Open

- **Repeated asks in one turn.** The tool counts as one tool round and one step
  of `max_steps` like any other call. Whether a model should be limited to one
  ask per turn, or nudged after a second one, is unproven; the `RepeatGuard`
  already catches the identical third call.
- **A jailed main agent** loses `ask` to `cap_to_jail_set`. Whether a jailed
  session (untrusted repository, still a human at the keyboard) should keep the
  tool — `JAIL_TOOLS` would have to name it — is a mode decision, not part of
  this plan.
- **The fixed last row's number.** It is rendered and keyed like the options up
  to nine, but the result never carries it as a choice. Whether it should be
  unnumbered at every size instead is cosmetic.
