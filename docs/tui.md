# Terminal UI

How the TUI behaves by design, how it hosts vim, and diagnoses of
terminal-specific issues.

## Vim mode hosting

The hjkl engine itself is capable — `dw`, counts, `ciw`/`ci"`, `.`, undo/redo,
visual delete, named registers, `/` search, macros, marks and `R` all worked in
the probe; `:` is a no-op by design (ex commands are the host's).

- **The box holds the text and nothing else.** hjkl's own `content()` ends with
  a newline that is in no row, as a file does. `VimEngine::content` takes it
  off, so that text taken out and put back is the same in both editors: the
  stash, a pane's draft, a restored message, and history, which compares the box
  with its entry to tell an edited one. A newline the user typed at the end
  stays.
- **Text that is put in leaves the cursor at its end**, as in the plain editor;
  hjkl would leave it at the old column. It also ends Visual mode and a
  half-typed chord, which would act on the new text.
- **The completion popup belongs to Insert mode.** It takes `Tab`, `Enter`, `Up`
  and `Down`, which in the other modes are vim's, the history's or "send". In
  Insert mode `Enter` accepts a row while something is left to complete, and is
  a newline otherwise, also after a finished command such as `:q`. An `@`
  mention takes one `Enter` also when it is complete, as in the plain editor.
- **It is open only with the cursor in what it completes**, in both editors: the
  last word, or the whole argument with the spaces in it, from behind its first
  character on. So a typo can be mended there and the word completed, while
  `Enter` before it, as in an upper line, is about that place.

## Transcript and frontend chrome

- **Activity sections fold, then list, then open one member body** (owner,
  2027-01-01). A section of consecutive thinking blocks and groupable tool calls
  sits behind one summary line; the three states and their transitions live in
  the shared core (`ActivitySectionState` in
  `crates/hrdr-transcript/src/activity.rs`: `Collapsed` → `Listed` →
  `MemberOpen`), and the TUI drives them in
  `crates/hrdr-tui/src/app/activity_list.rs` (`tool_groups` holds the listed
  sections, `open_entries` the member bodies open). Clicking the summary lists
  **one one-line row per member**: a thought reads
  `▸ thinking — <first line, truncated>` (with its settled duration when known),
  a tool reads `▸ ✓ shell: cargo test` or `▸ ✗ read: src/x.rs` — its status mark
  (spinner while running, `✓`, `✗`), the tool's name and its one-line summary (a
  shell call's first command line, otherwise the tool's own headline), a failed
  call's summary in the error colour. The caret `▸`/`▾` shows whether the body
  under the row is open. Clicking a member row toggles that member's body alone
  (`ChunkTarget::ActivityMember`), several open at once; the body renders under
  its row and a click on it closes that member, never the list. While listed,
  the whole expanded region — the member rows, the blank separator rows between
  them and any member body opened under a row — wears the theme's own surface
  (`Theme::activity_bg`, palette key `bg_activity`; `BlockKind::ActivityBody` in
  `ui/block.rs`), distinct from the transcript page and from the members' own
  block backgrounds, so it reads as one delimited block; the summary line stays
  on the page, and a separator row is the region's own blank separation (the row
  or body above drops its bottom pad for it and an untinted block below drops
  its top pad). A blank separator row stands between member rows: clicking it
  folds the list (`ChunkTarget::ActivityListGap`), while blank rows inside an
  open member body never do. Clicking the summary again folds the list and
  closes the bodies it held open, pinning the summary row where it was. Any
  click in a listed section, or a toggle from the keyboard, sets the keyboard
  cursor; once it is armed, `Up`/`Down` — or `j`/`k` with the editor idle in
  vim's Normal mode; a plain editor takes `j`/`k` as text — walk the summary row
  and the member rows, `Enter`/`Space` toggles the row under the cursor (the
  summary row folds the list), and `Esc` folds the list when the editor is idle
  and no turn is in flight; the cursor wears the hover highlight, and any other
  key, or its row scrolling out of view, drops it and reaches the editor.
  `/verbose` still shows every tool body in full and `/thinking on` every
  thought body, and the state is transient, never persisted. A tool row carries
  no duration: the transcript records no per-call timing — only a thought's
  `took_ms`.
- **The activity summary line is dynamic: closed counts, or settled counts plus
  the live tail** (owner, 2027-01-02). Its mark is the settled outcome — `✓`
  once a member finished without a failure, `✗` when a settled call failed, and
  a muted `·` while nothing has finished — never the spinner. **Closed** (no
  member of the section in flight): the mark and the muted past-tense counts of
  the finished members, each segment capitalised as its own statement, joined
  with `·` whose dots wear `theme.faint`
  (`✓ Thought for 1m 13s · Ran 4 commands · Read 6 files · Updated 1 memory`).
  Every built-in tool has an English count (`Ran 2 commands`,
  `Updated 1 memory`, `Delegated 1 sub-agent`) from the shared table
  `hrdr_transcript::tool_action`; an unmapped tool (an MCP tool) keeps
  `{name} {count}`. **Updating** (a member is in flight — a running tool or a
  thought streaming at the tail): the same settled part plus one final live
  segment in `theme.accent` bold, introduced by `▸` and ending in `…`, the
  present-tense phrase the turn status also uses (`▸ Editing a memory…`,
  `▸ Running "run the session tests"…`, `▸ Thinking…`); when that member
  settles, the live tail is replaced by its past-tense count. Only a member
  actually in flight puts the line in updating mode — a turn waiting on the
  model or writing text stays closed, and the turn status row (below) says what
  the turn is doing there. The live tail stays on the summary header in listed
  mode too. The settled segments pack with `pack_segment_rows` (`ui/panels.rs`,
  shared with the loader packer); the live segment is never dropped: it joins
  the last settled row when it fits there, wraps to a row of its own otherwise,
  and on a row too narrow for the whole phrase cuts its tail rather than losing
  its verb. Nothing on the line pulses or ticks — the pulse and the spinner stay
  on the turn status row and on the running member's own row. The settled rule
  lives in the shared core (`ActivitySummary` and `ActivityMark` in
  `crates/hrdr-transcript/src/activity.rs`), so the hub renders the same summary
  text; the TUI's `summary_lines` (`ui/tool_group.rs`) maps the mark and the
  spans and appends the live tail from `section_live_phrase`
  (`ui/working_line.rs`), and the row stands with its neutral mark while nothing
  has settled because it is still the section's click target.
- **A peer message folds to one summary line and opens on a click** (owner,
  2027-01-01). An agent-to-agent message — a received peer message
  (`PeerReceived`) or a sent or relayed one (`PeerRelayed`) — renders as a
  single row, `received message from {agent}: {first line of the message}` or
  `sent message to {agent}: {first line of the message}`, in the block's
  existing direction colours (`BlockKind::PeerReceived`/`PeerSent`;
  `theme.peer_received_border`/`peer_received_bg` vs
  `theme.peer_sent_border`/`peer_sent_bg`), so received and sent stay distinct
  folded and opened. The first line is the message's first line that carries
  content, sanitized through `first_content_line`
  (`crates/hrdr-transcript/src/label.rs`): control and invisible characters
  stripped, blank lines skipped, and cut to the block's inner width with an
  ellipsis. A message with no content line at all shows the prefix alone, so no
  summary ends in a bare colon. A relayed message names its target agent in the
  summary and keeps its sender on the opened header. Clicking the row opens the
  full message in place — the direction header (`← peer message from {sender}`,
  `→ peer message from {from} to {to}`) over the clean markdown body, built in
  `crates/hrdr-tui/src/ui/peer.rs` — and clicking it again folds it back. The
  expansion lives in `open_entries`, keyed by the entry's stable id (the same
  set the activity member bodies use), so it survives redraws and new entries
  landing above or below and drops when the entry is pruned; a peer message is
  collapsed by default and the state is transient, never persisted. The block is
  a `ChunkTarget::Entry` click and hover target, and the expansion is part of
  its body cache key. Nothing reaches the hub PWA: `forward_agent_event_to_hub`
  (`crates/hrdr-tui/src/app/hub.rs`) drops peer events, so the hub wire carries
  no peer message to render.
- **A diff taller than the transcript viewport is middle-truncated, and a click
  opens the full diff** (owner, 2026-12-30). A finished, successful
  `edit`/`replace` block renders in full while it fits the cap, which is the
  transcript area's height (`viewport`, the transcript region's row count) with
  a floor of three rows; taller than that, `split_diff_rows` and
  `cap_block_rows` in `crates/hrdr-tui/src/ui/diff_block.rs` split the block's
  laid-out rows around one marker row — `(cap - 1) / 2` rows above it and the
  rest below, so an even cap gives the spare row to the bottom half — and put a
  muted `⋮ N lines hidden — click to open the full diff` row between the halves,
  N being the screen rows the marker stands in for, always at least two. The
  capped block is `cap` rows, so at `viewport >= 3` it never exceeds the
  viewport; a shorter area — the layout solver can shrink the transcript below
  its `Constraint::Min(3)` on a one- or two-row terminal — still caps at three
  rows, and a block no taller than the cap is left in full rather than grown. A
  running diff keeps its live tail and a failed one its error text. The
  truncated block is a `ChunkTarget::Diff` click target, keyed by its transcript
  index and entry id so a click on a stale index whose entry has been replaced
  opens nothing. It is therefore also a hover target; clicking it opens the full
  diff in the full-page modal (`PopupKind::Diff`, `NoticePopup::diff`), whose
  title row names the call (`edit src/lib.rs`) and whose body wears the
  transcript's own diff colors (`diff_line_spans`), scrolled with Up/Down,
  PgUp/PgDn and the wheel and dismissed with Esc or its `[X]`. A diff that fits
  the viewport publishes no target and paints no hover. The capped rows are
  cached per viewport in `CAP_CACHE` (dropped with the transcript caches), so a
  terminal resize re-splits the diff, and closing the popup returns to the
  transcript at the scroll position it was opened from.
- **A full-page modal owns the page, composer included** (owner, 2027-01-02).
  While one is open — the `ask` question page, the `/model`, `/resume`,
  `/theme`, `/effort`, `/commands` and `/login` pickers, and the notice popup
  (`/help`, `/usage`, `/status`, `/background`, `/background <id>`, the
  truncated diff) — `App::modal_owns_page()` is the one predicate the draw,
  paste and mouse paths share. `ui::draw` lays out and draws neither the input
  pane nor its separator row, so the modal takes those rows and paints down to
  the status bar; the draft stays in the editor and the composer returns with
  its rects on Esc (the frame drops `input_rect` and the END/HOME buttons while
  the page is up). The status bar stays: under the notice popup its
  background-command count is still a live control (hover and click open the
  list), while the ask page, the selectors and the login modal swallow every
  mouse event beyond `[X]`. A paste reaches the login key field and is swallowed
  by every other modal, and a left click outside `[X]` (or a drag or selection
  in flight when the page takes over) is dropped rather than reaching the
  transcript or composer.
- **The transcript belongs to the conversation; frontend chrome is toast or
  popup, never an entry.** A slash command's status line toasts and its data
  output opens a dismissible popup, so nothing a command prints can split a
  streaming thinking block.
- **The session-opening banner is always shown, not verbose-gated** (owner,
  2026-12-21). The `App::new` welcome and `/reload`'s header repush
  (`reload_cmd` in `app/commands.rs`) render whatever `/verbose` says; they are
  the other exception to the rule above.
- **A prompt is drawn literally** (owner, 2026-12-27): the user's own text —
  markdown markers, `<T>`, asterisks, blank lines and indentation — never the
  markdown pipeline, and a queued message the same way; only tabs and control
  characters are rewritten (`expand_tabs`). The model's reply and slash-command
  output stay markdown.
- **A failed turn's notice draws as an error.** A system or notice entry
  starting with `ERROR_NOTICE_MARKER` (`[error] `, `hrdr-transcript`) gets the
  theme's error colour and the error bar; every producer puts it on — the
  session's turn, a sub-agent's worker, a replayed error record and a failed
  `/compact`. Its drawing shortens the text only when a trailing provider JSON
  body carries a message (`error_display_text`, `hrdr-app`); `/verbose` draws
  the whole text without the marker. The turn's `Done` pushes no second copy —
  the turn driver's notice (`AgentRegistry::start_turn`) is the one entry.
- **A sticky excerpt names the last user message above the viewport** (owner,
  2027-01-01). Scrolled away from the bottom, the transcript's top row carries a
  one-row band on the user's own surface — the prompt bar, a `↑` marker and the
  message's first non-empty line, trimmed, cut to the text area's width — and
  clicking it jumps to that message through the `pending_goto` path `/goto` and
  `/find` use. It is an overlay on the first visible row, never a reserved row,
  so the viewport height and every row and hit rect placed against it stay put —
  a wrapped transcript, a status line wrapped over several rows and the
  queued-message panel alike. It is hidden while following the newest output
  (the prompt being answered is the newest one) and whenever no user message has
  ended above the viewport's first row. `Shift+Up` jumps to the newest user
  message that starts above the viewport's first row — at the bottom, the newest
  prompt, or the newest one hidden above the viewport when the last prompt still
  sits on screen — and `Shift+Down` to the next user message, or back to the
  newest output past the last one, on the same jump. Every press lands strictly
  earlier, so the walk reaches the first prompt and stays put there; the band
  keeps its own rule and names the last message that has ended wholly above the
  viewport.
- **A summary block carries its own bottom pad row** (owner, 2027-01-01). Every
  untinted block wears one blank pad row above and below (`render_block_padded`,
  `BlockRole` in `ui/block.rs`) in the comfy layout style; two untinted blocks
  share a single gap row, so an untinted block that follows an untinted summary
  drops its top pad and the summary keeps its own bottom pad — the hover
  highlight covers the summary's text and both of its pad rows. Model text
  blocks stay on the page background (no tint, no left bar), and a zero-row
  block is transparent to the rule: the block after it sees the same
  predecessor.
- **Layout style: `comfy` (default) and `compact`** (owner, 2027-01-01). The
  vertical padding is decided in one seam — `flush` in `ui/assembly.rs`
  (`Neighbours`, `VerticalPad`) and `layout_pad` in `ui/block.rs` — and the
  layout style picks what survives it. `comfy` is the padded look above, byte
  for byte. `compact` (`layout = "compact"`, `$HRDR_LAYOUT`, `--layout compact`)
  draws every block as its body rows alone — the session header included — with
  no separator row between two tinted blocks and no blank row above a lent stats
  line, and gives the live panels no pad row and no separator either. It keeps
  the horizontal padding, the wrap width (the same text wraps the same way), the
  tints and the left bars. With no pad row a summary line's hover rect hugs its
  text row, and the live panels' row hits are measured without a top pad row.
  The style is part of `ChromeKey`, so a style change invalidates the cached
  block rows and the header's remembered height. `statusline_padded` stays its
  own setting, not tied to `layout`, and the input pane keeps its own padded
  chrome.
- **The session name sits on the right of the input box's top padding row**
  (owner, 2027-01-01). That row doubles as a status line for the box: the
  attachment, stashed-draft and history-position bits joined with `·` from the
  left, and the session's name right-aligned on the same row. Both sides share
  the editor's content band — the pane less the two-column padding either side —
  and the draw is `draw_input_pad_row` in `ui/mod.rs`, with the placement in
  `pad_row_name`. The left bits keep the columns they ask for; the name takes
  what remains after one blank column and is truncated with `…` when that is too
  narrow, so the name gives way first; the bits clip at the band's edge when
  they alone overflow, as before. A band the bits already fill drops the name,
  no bits leaves the name the whole band, and an unnamed session draws nothing
  on the right. The row's geometry is the same in both layout styles (the input
  pane keeps its own padded chrome).
- **Jail is said out loud** (owner, 2026-12-27): when the effective sandbox mode
  is [`jail`](sandbox.md#what-jail-does), the session header carries
  `sandbox  jail (read-only, no shell)` beside the other detail rows, `/status`
  prints a `sandbox: <mode>` line in every mode, and the hudr status bar adds
  hudr's own sandbox segment — unless your config places the segments itself or
  picks another preset (the native bar already had its badge).
- **So is `--yolo`** (owner, 2027-01-01): the hudr bar turns that same sandbox
  segment on for **every** mode but the default `write`, so an unconfined
  `--yolo` session cannot be mistaken for a confined one. The label is
  `sandbox_label`'s — `Yolo`, `Read Only`, `Jail` — and `Yolo` alone is drawn in
  the theme's warn colour (hudr's named `yellow`), which a `palette.sandbox_fg`
  in `[hudr]` still overrides. The badge follows the active pane's mode, as the
  bar's model, provider and context gauge do. Rules and the layout caveat:
  [status-line.md](status-line.md#status-line).

## Rebirth

The interactive TUI is the frontend that owns the graceful half of a `rebirth`
(see [tools.md](tools.md#rebirth) for the tool and its gating):

- **Hook attachment.** `App::new_with_options` sets
  `AgentConfig::rebirth = true` before `Agent::new`, creates the `RebirthHook`
  channel, attaches it to the main agent with `Agent::set_rebirth_hook`, stores
  the same handle on `AgentRegistry::set_rebirth_hook`, and forwards requests as
  `TurnMsg::Rebirth` to the event loop. `force_jail_agent` rebuilds the agent
  from `App::cfg` and reattaches the stored hook and registry handle; a jailed
  main session still has no `rebirth` tool because jail caps the tool set.
- **Preflight and graceful exit.** `run_loop` only wakes and forwards a request
  to `App::handle_rebirth_request`. The preflight fills `RebirthPreconditions`
  from live state (`running_subagents`/`retained_subagents` from the registry,
  active background commands from the background task registries,
  `park_waitouts`, `pending_humans(MAIN_KEY)` for queued user prompts,
  `pending_peers(MAIN_KEY)`, `queued_commands` for held commands, the unsent
  composer draft, pending attachments, Ctrl+S stash, non-empty drafts on other
  panes, `compacting` and `App::state().id`), and runs
  `validate_rebirth_preconditions`. A refusal replies `RebirthReply::Refused`
  with the named blockers and has no side effects. An accepted request closes
  peer admission with `shutdown_messaging`, re-checks the whole precondition
  snapshot (refusing and restoring messaging with `sync_messaging` if a peer
  message landed before admission closed), replies `RebirthReply::Accepted`, and
  runs `App::perform_rebirth_exit`: cancel the running turn,
  `reap_cancelled_turn`, record the one-shot `continuation` marker on
  `SessionState`, `save_on_graceful_exit` (clean-shutdown marker included), and
  `run_session_end_hooks`, returning `RebirthPlan { session_id, note }`. A save
  failure clears the armed marker, restores messaging and its undelivered count,
  reports the failure in the transcript and returns no plan, so the session
  stays alive. On success the messaging close matches an ordinary exit
  (`undelivered_on_exit` is reported once the terminal is restored).
- **Outcome and lock release.** `hrdr_tui::run` returns
  `RunOutcome::{Exit, Rebirth(RebirthPlan)}`. On both outcomes it restores the
  terminal (`drop(terminal)` / `drop(_guard)`) and drops `App` — releasing the
  session open-lock (`App::active_lock`) — before returning the outcome to
  `main.rs`. The plan carries the session id and continuation note; the original
  TUI startup command is dropped because the continuation replaces it.
- **Relaunch (`apps/hrdr/src/relaunch.rs`, Unix only).** On
  `RunOutcome::Rebirth`, `main.rs` calls `relaunch::relaunch`, which resolves
  the binary (`current_exe()` when that path still exists, else `hrdr` found on
  `PATH` through `find_program`; neither existing is a clear failure), rebuilds
  argv from the launch command line captured before clap — dropping the trailing
  TUI startup-command words and the `--` that introduced them while keeping
  every flag — sets `HRDR_REBIRTH_SESSION=<session id>` on the child and `exec`s
  in place (`std::os::unix::process::CommandExt::exec`): same PID, so the shell
  waits for the new process and the terminal the TUI restored is reused.
  Environment, working directory and stdio are inherited; the internal variable
  was already stripped from this process's environment at startup, so the child
  receives exactly the explicit target. A failed `exec` is reported on stderr
  with a nonzero exit, never an apparent success. Known limit: when the running
  binary is a different install from the one `cargo install` updated (running
  `target/release/hrdr` while `~/.cargo/bin/hrdr` is replaced), `current_exe()`
  still exists and the old build is relaunched; the new process's rebirth notice
  prints the binary path and version it actually runs from, so a stale binary is
  visible rather than silent.
- **Platform preflight and refusal.** `#[cfg(windows)]` refuses with "rebirth is
  not supported on Windows yet" before any save or quit side effect; any other
  non-Unix platform refuses with its own no-exec-support message; only Unix
  performs a rebirth. Both come from `hrdr_tui::rebirth_platform_refusal`, which
  the TUI preflight and the relaunch module both consult, so a rebirth that
  somehow gets past the TUI still refuses there rather than appearing to
  restart. Windows support waits on a spawn-and-wait path verified on a real
  console and is not claimed: Windows CI runs the refusal test
  (`a_rebirth_request_on_windows_refuses_without_side_effects` in
  `crates/hrdr-tui/src/app/e2e/rebirth.rs`, which also proves no save,
  continuation marker or turn cancel happens before the refusal), while the e2e
  tests of the accepted path, save failure, messaging shutdown/restore and
  precondition refusals are `#[cfg(unix)]`; Windows runtime behaviour is locally
  unverified and covered only by CI.
- **Explicit resume by id and continuation.** `apps/hrdr/src/main.rs` reads and
  strips `HRDR_REBIRTH_SESSION` before the Tokio runtime is built
  (single-threaded startup) and passes the target into `hrdr_tui::run`; the
  relaunch above sets the variable on the exec'd process. When set,
  `App::resume_rebirth_session` opens that exact session id through
  `list_sessions` + `Session::open_path`, refuses loudly when it is missing,
  unreadable or busy in another window (never falling back to a fresh or latest
  session), shows a visible `Entry::notice` naming the new process's
  `current_exe()` and crate version, and returns the continuation note.
  `App::startup_command` runs the note through the existing startup-command path
  (`dispatch_launch_command`, ignoring the original startup command). See
  [sessions.md](sessions.md#rebirth-continuation-and-startup-resume) for the
  persisted marker.
- **In-flight tool call.** A cancelled turn's open `rebirth` tool block is
  settled by `AgentRegistry::end_open_tools` through
  `App::settle_interrupted_turn`; the next turn's `INTERRUPTED_TOOL_RESULT`
  backfill in `turn_loop.rs` repairs the dangling assistant tool call in saved
  history before the continuation request is sent.
- **Hub attachment.** A hub-attached session is allowed to rebirth. The exiting
  process keeps its hub link until `App` drops, which drops the
  `HubClientHandle` and command forwarder (closing the connection), and the
  relaunched session reconnects through the ordinary startup
  `spawn_auto_connect_hub` when `hub.auto_connect` / `--remote-control` is
  configured.
- **Non-goals.** No self-update or network download of binaries — the agent runs
  `cargo install` itself and then calls `rebirth`; no rebirth for headless
  `hrdr run`, `hrdr mcp` or `hrdr acp` (the capability and hook are never
  attached); no general process supervisor — one Unix `exec` path, with Windows
  refused rather than claimed.

## Question page

The `ask` tool queues a question (`AskKind::Question`, `question#N`) and returns
at once, so the turn carries on; the user's answer reaches the asking agent
later as a user message naming the question. The page (`draw_ask_modal`,
`App::pending_asks`, `crates/hrdr-tui/src/app/ask.rs`) is the front of the open
queue:

- **Answerable at any time.** A queued question opens the page whether or not a
  turn is in flight, and stays open across the end of the turn that asked it.
  Only a blocking ask — a guardrail approval or an ACP provider permission,
  whose tool call is waiting — needs a live turn.
- **It is the queue's front.** The title names the ask — `question#N` for a
  queued question, `approval` for a blocking approval, which has no id the model
  saw — and how many asks are open (`· 2 open`), read live from the queue.
  Answering one pops it and moves the page to the next open ask; answering the
  last closes the page. Only the main agent is asked questions — a delegated
  agent registers no `ask` tool — so the title names no asking agent
  (`AskModal::new` takes no asker).
- **Esc or `[X]` settles the front ask.** For a queued question that is a
  dismissal: the asking agent is told the user dismissed `question#N` without an
  answer, and no option is assumed. A blocking ask's Esc still cancels the tool
  call. Cancelling the turn (`Ctrl+C`, `Ctrl+Enter` flush) settles only blocking
  asks — a queued question stays open and answerable.
- **Hub parity.** `AskPrompt` carries the open page's request id, question and
  options, and `AskQueue` states the whole open queue, each entry answerable by
  its own request id — `ask-<the ask's host id>` — which `HubCommand::AskReply`
  applies to whether or not it is the page's front; the hub's PWA draws that
  queue above its composer (see [hub.md](hub.md#pwa-stack)).

## Behaviour by design

- **Input-path unification UX.** Since "every user message is a queued `Steer`",
  a submitted message renders when its `Steered` event is pumped (a beat after
  submit) rather than synchronously, matching sub-agent behaviour. Intended and
  imperceptible with a fast pump; if it ever reads as laggy, pump the opener
  synchronously.

- **tok/s excludes tool time.** The generating marker divides streamed tokens by
  _model working time_: `infer_elapsed()` pauses while `tools_running > 0`, and
  the statistics rows hide while a tool call runs — the one-row turn status
  takes their place then, because the turn is still going even though the model
  is idle. By design: the rate reports model speed, not wall-clock throughput.
  Tracking wall-clock throughput separately is a feature, not a fix.

- **A running turn always shows one turn status row** (owner, 2026-12-27),
  without `/verbose`: a row below the last message, heading the live blocks, and
  it scrolls away with them. It sits **above the queued prompts** (owner,
  2027-01-02): a queued message always sits below what the turn is doing, while
  the todo, sub-agent and background panels stay below the queued prompts — the
  frame reads transcript, turn status, queued prompts, panels
  (`working_row_chunks`, `queued_chunks` and `live_panel_chunks` compose it in
  `ui/mod.rs`'s `draw_chunks`, each told what sits above it by `Above`). It is
  the **turn status** (owner, 2027-01-02): one animated line saying what the
  turn is doing — waiting for the model, writing, thinking, a retry, a running
  tool — with the wall time and the Esc Esc hint, and it stays as it is while
  the activity summary line gains its live tail. It says what the turn is
  **actually doing**, so the row still describes the work while the activity
  summary is collapsed and the transcript hides the call's words (a running
  `edit` or `replace` still shows its own block) (owner, 2027-01-01):
  `spinner waiting for <model>… · 6s · Esc Esc to stop` before the round's first
  token, `spinner thinking… · …` while a thought block is still open at the tail
  of the transcript, `spinner writing… · …` while reply text streams, and
  `spinner running <description> · …` while a tool runs. The description is the
  live call's own words: a `shell` call's `description` argument, quoted
  (`running "run the session tests"`), else the tool line's one-line summary
  behind the tool's progressive verb (`editing src/lib.rs`,
  `searching for pattern in docs/`) — the verb table is
  `hrdr_transcript::tool_action`, the same one the activity summary line uses
  for its live tail and its settled counts, and it covers every built-in tool. A
  tool outside that table is named by its own name (`running task`,
  `running git status --short`). Several calls in flight count them and, when
  the transcript holds the open call, name the newest
  (`running 2 tools: "run the session tests"`); a `ToolEnd` recorded between the
  turn snapshot and the transcript read leaves the count alone for a frame. The
  time is wall time since the turn began (the turn clock's `started`), in whole
  seconds through `human_duration`, and the spinner rides the same clock so it
  keeps turning while the model's own working clock is frozen on a tool call.
  The `Esc Esc` hint appears only on the main pane — the chord cancels the main
  agent's turn (or a `!command`), never a sub-agent's, so offering it there
  would be a lie. One row at every width: the hint drops first, then the
  description shortens along its phase's own ladder, and the row is cut at its
  tail last (which cuts the time, and even the spinner on a very narrow
  terminal). One mapped running call: phrase → kind (`editing a file`,
  `running a command`) → `running a tool`, one the verb table does not name:
  phrase → `running a tool`. Several calls: `running 2 tools: "…"` →
  `running 2 tools` → `running tools`, with no kind level. Waiting:
  `waiting for <model>…` → `waiting…`. `writing…` and `thinking…` have a single
  phrase. The row truncates rather than wraps, so the layout does not move
  between phases. `thinking…` needs no new provider signal: it is the open
  thought block at the tail of the transcript, which no delta alone can tell
  apart from reply text. **A retry the agent is waiting out takes the row**
  (owner, 2027-01-01):
  `spinner rate limited (HTTP 429) — retrying in 12s (attempt 2/10) · 6s · Esc Esc to stop`,
  counting the announced wait down on the same wall clock
  (`hrdr_agent::RetryWait::remaining`), its ladder the line then the wait alone
  (`retrying in 12s (attempt 2/10)`). The wait is live state on the pane, not a
  transcript row: the seconds move, the row goes back to the turn's own phase
  when the announced wait runs out or the attempt's first event lands, and a
  spent budget is announced by the turn's failure as before. With `/verbose` the
  retry line leads the statistics row; otherwise the statistics rows stay as
  they are while the model works, the short row covers the tool phase there too,
  and compaction's row is unchanged. The redraw ticker runs while the row shows
  and stops when the turn does.

  **The turn status row's colour pulses** (owner, 2026-12-30): a highlight band
  travels across the row's text, one step per `SPINNER_FRAME_MS` frame on the
  same clock the braille spinner steps on (`ui::animation_tick` —
  `ui/pulse.rs`), so the row reads as working rather than merely printed. It is
  the turn status row's own chrome and nothing else's: the activity summary line
  (its live tail included), a streaming thought's block line and a listed member
  row keep the static colours they had — the summary's live tail puts the
  present-tense phrase in the accent colour and does not pulse. The pulse moves
  no cells — every glyph and every column stays where it was, so the layout and
  the hit rects never shift. Which colours it may use depends on the frame's
  colour depth and glyph set ([tui-guide.md](tui-guide.md#theme)); with no
  colour and in the ASCII glyph set the row is static.

- `agent_names` is "best-effort under lock" (`hrdr-app` `helpers.rs`): empty
  while a turn holds the agent, so `@name` completion offers no sub-agents
  mid-turn; the completion memo is invalidated on `TurnMsg::Done`, so the empty
  answer no longer sticks. `agent_cwd`
  (`crates/hrdr-app/src/commands/helpers.rs`) now reads `agent.cwd()` without
  taking the agent lock (`AgentHandle::cwd` uses its own small `Mutex<PathBuf>`)
  rather than falling back to the process cwd; the TUI uses `App::tools_cwd`,
  which falls back to the app's own `dir_cwd` — fixed 2026-10-16.

- **A failed turn that waits is named above the input**, with the time of the
  next try or with what starts it again
  ([providers.md](providers.md#starting-a-failed-turn-again)). It gives way to a
  confirmation and to the scroll buttons. `Esc` twice lets go of the turn, on
  the timer or not, under the rule for running work: the editor is idle first,
  so leaving vim's Insert mode does not count, and a draft stays. `Ctrl+C` on an
  empty input does so too. `next_event_wake` hands the time out only while the
  turn could start, because a passed time wakes the loop at once, over and over.

- **A bulk working-tree change is one summary line, not a flood** (accepted
  2027-01-01). `FileWatchTracker::evaluate_paths` collapses a flush holding more
  changes than `WATCH_BULK_PATH_THRESHOLD` into one `Entry::system` per agent
  and source, naming the source and the file count and carrying no diffs, so a
  `git checkout`, branch switch or formatter run over the tree costs a line
  instead of one entry per path; an ordinary edit of a few files keeps its
  per-file notice and unified diff. The watcher and the turn-start baseline walk
  also ignore `.worktrees/` and any child directory carrying its own `.git`
  entry (a nested repository or another agent's worktree), so parallel agents'
  worktrees never reach this session's transcript.

- **A watched file change in overlapping agents goes to the call that started
  last** (accepted 2026-12-23). `FileWatchTracker::attribution_for` cannot
  observe which running call wrote a file, so it credits the latest-started
  candidate (still running, or ended within the debounce window). A long
  main-agent `shell` whose writes land while a sub-agent's shorter call runs is
  therefore shown in the sub-agent's pane. Telling them apart needs per-process
  write attribution the file watcher does not provide; the guess stays.

- **Following the focused agent's model with a theme** (2027-01-01). With
  `follow_model_theme` on (off by default), the theme is decided at startup and
  again whenever the focused agent's `provider://model` identity changes —
  `App::focus_pane` and the pane sync's two fallbacks (a restored row, and a
  released pane yielding the focus to main) move it with the focus, while
  `App::retheme_if_model_changed` picks up an identity change that lands without
  one: a `/model` switch (`App::update_chrome`), a resumed or auto-resumed
  session (`App::adopt_state_inner`), and the agent publishing its own chrome
  into the registry (the pane sync). Every path goes through one function,
  `App::apply_focused_theme`, which makes the theme for the current colour depth
  and drops the transcript cache; an unchanged identity, and a session with
  following off, re-theme nothing. The focused pane's agent picks the theme: a
  `[model_themes]` rule for its `provider://model`, then its provider's harness
  palette, else the configured `theme`. A manual `/theme <spec>` pick turns
  following off for the session, with a notice, and a config reload keeps it
  off. The rules are in
  [tui-guide.md](tui-guide.md#following-the-focused-agents-model).

- **Plain editor: a draft ending in `\` does not submit on Enter** (kept
  2026-12-23). `pending_backslash` in `hrdr-editor/src/plain.rs` is true when
  the char immediately before the cursor is a backslash, so `\`+Enter inserts a
  newline and strips the backslash (Alt/Shift+Enter also insert newlines);
  deliberate escape design, noted for users who type Windows paths or LaTeX.

- **The input wrap model counts a `\t` as one cell** (2027-01-01). A tab reaches
  the input only through paste, recall or `$EDITOR` (Tab inserts no tab: the vim
  editor expands it to spaces, the plain editor ignores it; block bodies still
  expand tabs at `TAB_WIDTH` in `hrdr-tui`, as above), and the painted row and
  the cursor column measure it as `TAB_WIDTH_CELLS` in `hrdr-editor`: hjkl's
  `wrap_segments` fixes a tab at one cell, the host publishes that as the
  viewport's `tab_width` so `BufferView`'s paint and the cursor math expand it
  to the same cell, and `char_width` gives the plain engine's layout the same
  width with its renderer painting the blank cells. A tab-bearing line therefore
  wraps at the right edge like any other single cell, and a normal-mode cursor
  on a full one keeps its row rather than growing the box.

- **The agent list groups by type, in first-appearance order** (owner,
  2027-01-01). The main agent stays pinned on top; each sub-agent type
  (`PaneRow.kind` — the profile it runs as, else `subagent`) forms one
  contiguous block whose place is the spawn order of its oldest listed agent, so
  a type first seen later appends below the groups already there. The rank is
  read from the current `pane_rows`, nothing is carried between calls: a group
  can drop lower only when its oldest listed agent's row drops out while a later
  agent of that type is still listed — the next-oldest listed agent then anchors
  it, and the groups below it move up. The panel is a column of click targets —
  a click on row N switches to agent N — so running-group-first or newest-first
  ordering was declined: those reshuffle the rows whenever an agent starts or
  finishes. Inside a group the running and idle rows come before Done, stable by
  spawn order, so a finished oldest agent keeps its group's place while it is
  listed and sorts to the bottom of it. No group header rows: every row prints
  its type (`kind · title`), and a header would spend a row that is not a click
  target. The panel draws one page of the grouped list at a time — the page that
  holds the agent on screen while the reader has not scrolled it — and names the
  rest in its header ([Live panels](#live-panels)).

## Mid-stream retry partials

`drain_stream` forwards `AgentEvent::Text` to the frontend as it arrives, so a
stream that fails after emitting some output and is then retried — by
`RetryBudget` on a transient error, by `recover_context_overflow` on a
drain-time `context_length_exceeded`, or by `drop_unsupported_param` —
re-streams the model's reply from the start, and the frontend has no signal to
discard the first partial. It is not doubled into one block: every retry path
puts a boundary between the partial and the restreamed text, and
`transcript::apply_event` starts the restreamed text as a new assistant entry
after it. The overflow and the dropped parameter add a `Notice` row (the
compaction notice, the queued notice); the budget's retry adds none — it is the
live wait the turn status row counts down — and instead
`hrdr_transcript::close_open_text` closes the partial's reply block, which is
the same boundary without a row. The boundary reaches the disk too: the log
keeps a `Record::Retry` line for it, written without a canonical stamp, and
`fold_lines` calls `hrdr_transcript::apply_retry_boundary` for that line, so a
resumed session and the hub PWA's fold — both read through `fold_lines` — split
the two blocks exactly as the live transcript did
([sessions.md](sessions.md#persistence-format) for how an older build reads that
line). So the user sees the partial, then the whole reply, on the screen and
after a resume; the history the model sees holds only the reply. Pinned for the
drain retry by
`mock_server::retries::a_mid_stream_retry_keeps_the_partial_and_the_reply_apart`
(mutation-checked 2026-10-19 without a boundary: the two run together as "Half
an ansThe whole answer"; mutation-checked 2027-01-01 for the close: dropping
`!entry.closed` in the reducer's text arm makes them run together again), and
across the disk by
`transcript_log::tests::a_retry_in_the_log_keeps_the_partial_and_the_restreamed_reply_apart`
(2027-01-01: dropping the `Record::Retry` write, or the fold's
`close_open_text`, glues them the same way), and for the overflow by
`a_mid_stream_overflow_keeps_the_partial_and_the_reply_apart` (2026-10-20:
without its two notices the same run-together). The dropped parameter's path is
by reading — a parameter is refused at connect, before any text. Hiding the
partial outright needs a "discard what I streamed for this round" event, which
is a protocol change across every `AgentEvent` consumer and the transcript log,
not a local one — not worth it while the partial is labelled. Re-confirmed
2026-12-23: keep the labelled cut-off partial.

A stream that breaks off while the model is still thinking is the same boundary
one block over: the retry settles the open thought at its own time, so the next
attempt's thinking is a second thought block rather than an append to the first,
and the first one's `took_ms` stops at the retry instead of running through the
wait. Live and read back it is one function
(`hrdr_transcript::apply_retry_boundary`); pinned by
`transcript_log::tests::a_streamed_retry_between_two_thoughts_keeps_them_apart_live_and_on_read`
(2027-01-01: dropping the settle from the `Record::Retry` fold glues the two
into "weighing the optionsweighing them again" with no duration, and the pair is
folded both ways in the one test).

## Terminal titles on Windows

- **Terminal titles — Windows report unresolved.** Title shipped
  (`hrdr-tui::app::title`), and the pty test asserts the OSC title through
  ConPTY on Windows (`apps/hrdr/tests/tui_pty.rs`). The reported "tab stays
  PowerShell" never reproduced; the missing datum is which terminal and profile.
  Keep until it recurs.

## Live panels

- **Bounded height, one page at a time.** The three live panels that close the
  transcript — the todo list, the agent switcher and the background commands —
  each draw at most `LIVE_PANEL_MAX_ROWS` body rows, so the share of the screen
  they take is the same however long their list is. A body that fits is drawn
  whole with no header and no other scrolling chrome; a longer one spends its
  first row on a muted header naming the panel and the window it shows
  (`agents 3–6 of 12`, `todo 1–4 of 7`, `background 4–7 of 7`), and the rest of
  the rows are a wheel notch away. `panel_window` picks the window (pure, so the
  arithmetic is unit-tested) and `window_body` draws it, rebasing the click hits
  onto the rows actually drawn — a hidden row publishes no hit, and a drawn one
  keeps the action of the row it shows (`RowHit::Agent` still switches to the
  agent named on that row).
- **Each panel scrolls on its own.** `App::panel_scroll` holds one `PanelScroll`
  per panel (`PanelId`), and a wheel notch over a panel scrolls that panel one
  row rather than the transcript behind it — one row, where the transcript's
  notch moves `MOUSE_SCROLL_LINES`: a panel shows a handful of rows, and a page
  per notch would skip the rows being stepped through. The frame publishes each
  panel chunk's screen rect in `App::panel_hits`, and `App::on_mouse` checks it
  before its transcript wheel handling, so a panel notch leaves the transcript
  scroll, its selection and the reader's place in it alone. The state keeps the
  row the last frame drew (`start`) and the row the reader scrolled to
  (`offset`, `None` while following). A notch needs no bounds of its own because
  the next draw clamps the window inside the list and writes the row back: the
  clamped row for a scrolled panel, so a burst of notches lands at the end of
  the list rather than overshooting, and `None` for a following one — writing
  the followed window back as an offset is what would end following after one
  draw. A resumed session resets both the rects and the offsets (a fresh
  session's panels open on their own active rows).
- **Unscrolled panels follow the active row.** With `offset` unset the window
  puts the panel's own active row at its bottom: the focused agent
  (`panes.active()`), the in-progress todo, or the newest running background
  command (the highest `BackgroundTask::id`). Following survives every redraw —
  the stored offset stays `None` however the frame wrote the window — so a focus
  switch or a new background command moves the page with the active row. A list
  that fits again clears the offset, so a panel that was scrolled and then
  shrinks back to its page follows its active row once more. The background
  panel's old `… N more` fold is gone with this: the panel lists every running
  command, windowed, and the full `/background` list stays on the status-bar
  count, `F3` and `/background`.

## Todo panel cut-off report

- **Todo panel cut off 1 row at the bottom when following — probed on the resume
  path 2026-08-07, still not reproduced, and the gap is now covered.** The
  untried variable is driven for real: two e2e probes resume a saved session
  through `resume_locked_path` (the jsonl rebuild + follow-state re-pin) and
  render at every height 11–30, with and without a finished sub-agent, asserting
  the panels' last body rows stay above the transcript area's last row. Both
  pass; injecting the reported geometry (the transcript area ending a row early)
  makes them fail in exactly the reported shape, so they are discriminating
  rather than vacuous. If the report resurfaces, the candidates remain
  `draw_chunks`' `scroll`/`inner_scroll` off-by-one at the bottom, or the
  live-panel chunk heights vs the transcript area.

## Cursor flicker

The user sees transcript-to-input cursor flicker in Alacritty and Windows 11
Terminal. Cause: `cursor_backend::draw_frame` hid the cursor before every frame
and re-showed it after, while the TUI draws on every key/message and every 120
ms spinner tick (`SPINNER_FRAME_MS`) — up to ~8 hide/show toggles a second; each
show restarts the terminal blink phase, and the hide-to-show gap spans the diff
write. Ratatui's show-before-`set_cursor_position` order was already neutralized
by the backend's deferred show, so it was not the cause. Two fixes were
prototyped and reverted: a 250 ms reveal debounce hides the caret for the whole
duration of an animated turn (a blocker), and a no-toggle model with
synchronized-output frames fixes it on crossterm but is deferred with the
migration.

**Decided 2026-12-11:** the cursor-flicker fix waits for this migration; ttyr's
backend and cursor handling may remove the issue outright, so re-check then
before writing any crossterm-specific fix; visual confirmation in Alacritty and
Windows Terminal is still outstanding. Diagnosis:
[tui.md](tui.md#cursor-flicker).

## Terminal backend (ttyr)

Decided for the move from crossterm to `ttyr`
([ttyr-migration](plan/ttyr-migration.md)), owner, 2026-12-21:

- **Windows consoles without VT processing are dropped.** Such consoles are
  Windows before 10 1511, or a console with VT processing switched off by
  policy. The TUI fails to start there with raw mode's error; the headless
  `hrdr run` chrome, which runs outside raw mode, turns VT processing on for
  stderr itself (`SetConsoleMode` through `windows-sys`, adding its
  `Win32_System_Console` feature) and prints uncoloured when that is refused.
  crossterm leaves the workspace entirely. Accepted cost: colour and the TUI on
  consoles nobody has reported using, against keeping a second terminal library
  and its colour gate for one fallback.
- **win32-input-mode is on under Windows Terminal** (`Mode::Win32Input`,
  `CSI ? 9001 h`), so Ctrl+Enter, Ctrl+I and Ctrl+M can be told from Enter, Tab
  and Enter again while bracketed paste keeps working. Accepted cost: key
  releases and lone-modifier events are filtered before `App::on_key`, and a
  paste's line breaks, which ConPTY then sends as bare `\r`, are normalised,
  with a PTY test for it.
- **Synchronized output (mode 2026) is written unconditionally** around each
  frame, with no startup query: terminals ignore a private mode they do not
  know, as DEC modes are specified to, and a query would cost a round trip
  before the first frame, where nothing waits on the terminal today.

## Idle logo

- **Idle logo verification gaps:** Visual behavior in Windows Terminal/Alacritty
  was not reproduced. Wide/combining glyph clipping remains unmeasured. The
  header-visibility pass's cost was measured 2026-10-20 with a throwaway probe
  (deleted) in `--release` on Windows, 120×40, header on screen: 118.7–120.1 µs
  per frame with the pass, 114.7–118.8 µs with it disabled — inside run-to-run
  noise. Overlay coverage intentionally does not affect animation eligibility;
  only transcript viewport visibility does.

## Clipboard

- **`hjkl-clipboard` Windows backend — reviewed 2026-10-18 (0.42.2).** Read in
  full, plus one live read-only probe (another process holding the clipboard
  open); no write was run, since it would wipe the owner's clipboard. Sound:
  `CloseClipboard` on every path, `GlobalFree` only when `SetClipboardData`
  fails, FFI types and constants right for x86_64 and aarch64 (by reading).
  Fixed in hrdr the same day: vim `"+p` kept Windows `\r` (`clipboard_text` in
  `hrdr-editor/src/host.rs`). **Upstream** (kryptic-sh/hjkl): fixed there
  2026-10-20 in `99b0d328` — `OpenClipboard` retried, lossy `CF_UNICODETEXT`,
  `dib_to_png` honouring `biCompression`/masks with all-zero alpha read as
  opaque and no `i32::MIN` overflow, `cf_hdrop::parse` tolerating a trailing odd
  byte, and a 256 MiB read cap — on top of `b2e2e257` (allocate before
  `EmptyClipboard`, 2026-10-18). Each was shown red by reverting it; the ignored
  real-clipboard round trip was not run (it would replace the owner's
  clipboard). **hrdr now carries both:** the stack moved to 0.46.0 on
  2026-12-03, so `b2e2e257` and `99b0d328` are in. Left upstream, by decision or
  nature: `set_text` stops at an interior NUL (`CF_UNICODETEXT` is
  NUL-terminated, so the format cannot carry one); line endings are not
  converted (hjkl's own backlog holds that decision; hrdr strips `\r` in
  `clipboard_text`); `get_png`/`get_bytes` copy the whole `GlobalSize` block,
  whose slack past the written bytes the PNG and CF_HTML parsers ignore; 16-bit
  and palette DIBs are still refused.

Clipboard calls stayed on the UI thread (2026-10-18; the open question is the
[backlog item](backlog/clipboard-prefers-image-over-text.md)) for two reasons:
hjkl's `Host::read_clipboard` is synchronous, so the `"+p` read cannot move at
all; and a write worker alone opens an ordering trap — `"+y` then `"+p` would
read the OS clipboard before the worker wrote it and paste the old contents,
unless the read first waits for the worker to drain. (`Clipboard` is
`Send + Sync`, and hjkl-clipboard's `MockBackend` records writes.) And
`clipboard_paste` prefers `Png`, which `WindowsBackend::available` reports
whenever `CF_DIBV5` is listed — Office puts a bitmap beside its text, so Ctrl+]
on copied cells likely attaches a picture of them (unverified: no Office here).
Not verified: delayed-render stall lengths, real PrintScreen/Snipping Tool
output, aarch64.

## Background command panel

- **Session-wide, live, and browseable.** The status bar counts running
  `BackgroundKind::Command` entries across the main agent and sub-agents, and
  the live panel lists them (id, label, and the last non-empty log line) from
  cloned snapshots (`running_count_across` / `running_rows` in
  `hrdr-app/src/background.rs`); the registry lock is never held while
  rendering. `/background` or `F3` opens the keyboard/click-selectable command
  list (finished commands included, `[owner]` marking a sub-agent's),
  `/background <id>` or a row click opens a live-refreshing detail popup, and
  the panel itself draws one page of running commands at a time, the wheel over
  it showing the rest ([Live panels](#live-panels)). The popup/list kinds and
  key handling live in `PopupKind::BackgroundList` / `BackgroundDetail` and
  `App::popup_key`.
- **Rows show a compact label, then the log's last line in its own column.**
  `background_row_line` (`hrdr-tui/src/ui/panels.rs`) lays one command out as
  one line: a muted leading column (spinner, `#id` right-aligned to the widest
  id on screen, a sub-agent's `[owner]`), the label cut to two fifths of what is
  left and padded to it, then the last log line in a muted suffix whose
  whitespace is collapsed and whose home directory reads `~`. The label, the
  owner and the log line each pass through `expand_tabs`, so a live escape in a
  command's text cannot reach the terminal. The label is the compact form
  (`hrdr_tools::compact_background_label`), which keeps the `<type>: ` prefix
  and replaces the command after it with a script's own name when an interpreter
  runs it, or else the command's first words, shared with the `/background` list
  rows (`format_background_list_row`) and a watch run report's own label
  (`watch #N run M:`, `deliver_watch_run`). A running command's stored
  `BackgroundTask::label` stays full and is what the detail popup shows.
- **Retention is agent-side.** A finished `BackgroundKind::Command` row stays
  for the configured `retention_command_purge_after` window (`retention_expired`
  in `hrdr-agent/src/turn_state.rs`; the registry prune and `drain_background`
  own its expiry) so `/background` can still show its output. The view never
  ages a row out itself.
- **Layout traps.** The status-bar hit rect is computed from the spans actually
  laid out by `draw_statusbar` (truncation and wrap can drop or move the
  section, and a dropped section publishes no rect). `F2` is reserved for
  `/errors` (backlog), `Ctrl+B` is vim page-up (so `/background` uses `F3`), and
  `panel_items` (`hrdr_app::subagents`) is a public helper currently called only
  from tests and includes sub-agent rows, so the command panel does not build on
  it.

## `!command` output

A `!command` is a detached background command whose row carries the command line
(`BackgroundTask::user_command`), so `drain_background` leaves it alone and it
wakes no one. The TUI delivers it once the session is idle, or as the next turn
launches, whichever comes first (`deliver_user_shell_results`): a shell tool
block, shown open, and a history note the next request carries. The block is
recorded as `ToolStart`/`ToolEnd` events on the main agent, not pushed into the
pane: the session's transcript file is the fold of those events, and an entry
pushed to the pane alone is gone after a resume. They are logged with
`AgentRegistry::record_outside_turn`, which leaves the turn clock alone.

Leaving the conversation (`/resume`, `/new`) or jailing the session stops or
drops its commands and names them. Quitting gives up a resume still pending and
delivers first.

A `!command` typed while the session's agent is busy waits its turn on the input
queue instead of being refused (`QueuedCommand::Shell`, run by
`App::run_due_input` as the turn ends); one `!command` runs at a time, so a
second queued behind a running one keeps its place until that one ends. A
submitted draft is split by line first (`hrdr_agent::split_draft`): each line
starting with `/`, `!` or `:!` is one item, each run of other lines one message,
and the items submit in the order written. An item that fails stops the draft:
the items already submitted stand, its error is shown, and the lines after it go
back into the input box.

A running `!command` is nothing the model waits on: it arms no idle nudge, holds
back no turn-end nudge, peer message or retry of a failed turn, and a todo
cannot wait on it. An ACP backend keeps its own history, so the next ACP prompt
carries the note (`MessageOrigin::Note`) ahead of the message. A request that
carries a note marks it `User`, and a failed ACP prompt takes the mark back. A
turn that brings no message sends a new ACP session everything after the last
message that is not the user's. One that goes on or is resumed gets only the
last message, if it is the user's, and any unsent notes: after a note, the note
alone.

## Status line

- **Renderer selection.** `statusbar_renderer` defaults to `hudr` (the bundled
  in-process renderer) and accepts `native` as the opt-out to the built-in
  section bar; `statusline_command` outranks both. `statusline_command` spawns
  its command with the JSON payload on stdin (`sh -c` on Unix, `cmd /C` on
  Windows), parses ANSI SGR output into spans, enforces a 2 s timeout that kills
  the command's process tree, and refreshes on turn/usage/sub-agent/cwd/session
  changes, resize, and `statusline_interval_secs` (default 1; `0` = events
  only). A failing command keeps its last successful line with a muted
  `status line failed` marker, or paints the reason when it never produced one.
  While a custom command renders the line there are no hit rects (the clickable
  `bg N` count belongs to the native bar); select-to-copy still works through
  `status_rect`.
- **Padding.** `statusline_padded` (default `false`; `$HRDR_STATUSLINE_PADDED`,
  `--statusline-padded` / `--no-statusline-padded`) decides whether the status
  row wears the block's blank row above and below it. The snug default sits the
  row flush against the input box and the screen's bottom, keeping the block's
  left/right padding (`render_block_flush` in `ui/block.rs`); the padded style
  keeps the two blank rows and the transcript viewport gives them up — the
  transcript is bottom-anchored, so an overflowing conversation scrolls its
  oldest rows off the top, keeping its newest row visible, rather than clipping
  its newest rows. The style applies to all three renderers, and the clickable
  `bg N` row offset follows the padding (`statusline_pad_rows` in
  `crates/hrdr-tui/src/ui/status.rs`).
- **hudr remains the status-row default.** hrdr depends on `hudr` with
  `default-features = false`, builds a typed `HudInput` for the in-process path,
  and keeps hrdr's own `[hudr]` table as raw TOML layered over hudr's config by
  `hudr::config::Config::apply_value` (hrdr does not duplicate hudr's schema).
  The frame's glyph and colour decisions are applied to the loaded config last
  (`Config::limit_to_ascii`, the frame's colour depth), so the table reaches
  hudr exactly as written, and the render cache is keyed on the payload, the
  width, that table, those decisions and the sandbox mode. hudr's config files
  are watched beside hrdr's own, and an event for one drops the cache for the
  next frame, which loads them again. A hudr row is one row — of a multi-line
  hudr layout only its first line is painted — and publishes no click targets;
  hudr's `wrap` layout is not used yet.
- **Payload shapes.** The flat keys in the payload are canonical; the nested
  `cost`, `vim`, `subagents` and `quota` shapes are hudr-compatibility keys
  emitted only when their figure is known (`subagents` always, empty at zero).
  Provider quota/rate-limit fields (`quota`, Anthropic rate-limit headers,
  Codex/ChatGPT windows, ACP quota) come from what the provider reports; see
  [usage.md](usage.md) for the per-provider sources and decisions.
- **Traps.** Never spawn the custom command on the UI thread or render while
  holding the registry locks; ANSI escapes must be parsed width-aware with
  `unicode-width`; a command that prints nothing or exits non-zero must not
  blank the bar, and Windows quoting/paths must never assume `sh`.

## `/usage` page graphs

The `/usage` page is text (`render_usage_page` in
`crates/hrdr-agent/src/usage_report.rs`), printed into the transcript as text,
so its graphs are text too: a share the page has both numbers for — a quota
meter's used of its limit, the main agent's context of its window, its prompt
cache's read share of the measured prompt — carries a bar (`usage_charts.rs`,
block glyphs, or `#`/`.` in the ASCII glyph mode) beside the figure, and the
figure stays printed. There is no sparkline or distribution chart: the page's
data holds no per-day series and no per-model spend breakdown. A bar is sized
from the finished row inside the width the page renders at — the modal's content
width, which the TUI passes from the terminal (and re-renders when the terminal
is resized while the page is open), falling back to `PAGE_ROW_COLS` before the
first frame measures it — so a row that fills that width keeps its figures and
drops the bar, and no bar wraps mid-bar; the tokens row's figures alone run past
an 80-column modal, so its prompt-cache bar needs a wider terminal.
`agent_usage` renders the provider cards at `PAGE_ROW_COLS` with the same bars
in ASCII, so the agent reads what the page shows.
