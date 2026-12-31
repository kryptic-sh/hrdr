# Rebirth: restart the running session in place

_Plan — 2026-12-31_

Status: **planned** (owner accepted the direction, 2026-12-31). A
main-agent-only `rebirth` tool gracefully ends the running interactive TUI,
saves, relaunches hrdr and resumes the same session — messages, transcript, todo
list, goal, model/profile and id — on the new binary, then continues the work.
The motivating case is an agent that ran `cargo install --path ...` and wants to
finish the task on the new build without the user reopening the session by hand.

## Decisions

- **Frontend-owned restart.** The tool never execs hrdr itself. It sends a
  `RebirthRequest` through a `ToolContext` hook the interactive TUI attaches
  (the `AskQueue` / `Agent::set_ask_queue` pattern, plus the matching
  `AgentRegistry` setter). The TUI wakes, cancels the current turn, runs the
  existing graceful-exit path (`save_on_graceful_exit`, background stop,
  `session_end` hooks), drops `App` so the session open-lock is released
  (`App::active_lock`, released when `App` drops), restores the terminal
  (`drop(terminal)` / `drop(_guard)` in `hrdr_tui::run`), and returns a rebirth
  outcome to `apps/hrdr/src/main.rs`. If saving fails, hrdr stays alive and
  reports the failure — no restart.
- **Main agent only, interactive frontend only.** `rebirth` is registered for a
  non-delegated main agent when the interactive frontend supplies the capability
  and hook; sub-agents never get it. Headless `hrdr run`
  (`Persistence::Ephemeral` in `apps/hrdr/src/headless.rs`), `hrdr mcp` and
  `hrdr acp` neither register nor offer it, and a call that somehow reaches the
  tool with no attached hook refuses clearly instead of doing anything. A
  hub-attached TUI session (`App::hub_client.is_some()`) is refused by the
  rebirth preconditions rather than guessed at; hub re-registration is out of
  scope.
- **Tool contract.** One optional `note` argument: the continuation prompt sent
  after restart, defaulting to “Rebirth complete — continue the work from where
  you left off.” The tool description tells the agent to wrap up first:
  finish/park/commit work, update todos/goal/backlog, stop background work, and
  release sub-agents.
- **Preconditions (refuse with a clear error naming what is still live, no side
  effects):** no live sub-agents remaining (running or retained — the agent is
  told to finish/cancel/release them; a saved session is not a substitute for
  clean wrap-up), no active background commands or watches, no parked calls
  (`park_waitouts`), no queued user or peer input, no held commands, not
  compacting, not hub-attached, and the session has a persisted id it can be
  resumed by. Queued user input comes from
  `AgentRegistry::pending_humans(hrdr_agent::MAIN_KEY)` and queued peer input
  from `AgentRegistry::pending_peers(hrdr_agent::MAIN_KEY)` (or
  `Mailbox::waiting()`), while `App::queued_commands()` covers only held
  commands (`InputQueue::queued_commands()` / `Mailbox::held_commands()`, the
  `Held::Command` cases): a user prompt queued during the turn is moved into the
  composer by `cancel_model_turn(true)`, is not persisted, and would be lost
  across exec if the precondition read only held commands. The current turn is
  the only running main work; it is what the TUI cancels.
- **Resume and continue.** Save through the existing graceful-exit path, adding
  a one-shot persisted continuation marker (a serde-defaulted field on
  `SessionState` carrying the note) consumed on resume. The new process gets an
  explicit same-session resume target — internal `HRDR_REBIRTH_SESSION` env var
  (not auto-resume-latest) — resumes that exact session id, shows a visible
  rebirth notice in the transcript, and auto-starts the continuation turn with
  the note.
- **Relaunch.** Resolve the binary as `current_exe()` if that path still exists,
  otherwise `hrdr` found on `PATH` (the Linux deleted-inode case after
  `cargo install` replaces a running binary). Known limit: when the running
  binary is a different install from the one `cargo install` writes (for example
  running `target/release/hrdr` or `/usr/local/bin/hrdr` while
  `~/.cargo/bin/hrdr` is updated), `current_exe()` still exists and the old
  build is relaunched successfully-looking; the new process must therefore show
  the binary path it actually runs from (and its version) in the rebirth notice,
  so a stale binary is visible rather than silent. Preserve the environment and
  launch flags; drop the original TUI startup command because the continuation
  replaces it. Unix uses `std::os::unix::process::CommandExt::exec` with the
  same PID so the shell waits cleanly. Windows fails loudly as unsupported in
  the first slice; do not claim Windows support until spawn-and-wait is verified
  on a real console.
- **Lock and session order.** Save and drop `App` releases the open-lock before
  exec; the new process explicitly resumes the saved id and re-acquires the
  lock. The id comes from TUI state (`App::state().id`, set by the first save);
  if it is absent or any save fails, no restart happens.

## Principles

- **Never lose work silently.** Every precondition refuses rather than discards.
  A save failure keeps the current process alive and tells the user why.
- **One owner for the restart.** The TUI owns graceful shutdown and the lock
  release; `main.rs` owns binary resolution and exec. The tool only requests.
- **Reuse the existing seams, add no dependency.** Graceful exit, session save
  (`save_session` / `SessionState`), the open-lock (`SessionLock`,
  `acquire_open_lock` / `acquire_session_lock`) and the ask-queue hook pattern
  are the building blocks; the plan adds only the hook, the marker, the explicit
  resume-by-id startup path and the exec.
- **No real exec in tests.** Tests drive a fake hook/outcome through the TUI and
  a plan-resolution unit in `main`; the actual `exec` is checked by a recorded
  manual run, never in the suite.

## Design

### Tool, hook and gating

- `hrdr-tools` gains `RebirthHook` and `RebirthRequest` (carrying the resolved
  note), a `ToolContext::rebirth: Option<RebirthHook>` field, and the
  `RebirthTool`. `hrdr-agent` gains `Agent::set_rebirth_hook` and
  `AgentRegistry::set_rebirth_hook` mirroring `set_ask_queue`, called by
  `attach_main_agent` (`crates/hrdr-agent/src/session_host/attach.rs`) or the
  TUI startup once the frontend is attached. A request carries a oneshot reply
  so a refusal comes back to the tool as an ordinary tool error; when accepted,
  the TUI cancels the turn and the tool future never returns a result.
- Registration is gated in `crates/hrdr-agent/src/agent_impl/construction.rs` on
  `!config.delegated` plus a frontend-supplied capability flag the TUI sets
  before `Agent::new` (the frontends that must not offer it never set it), so
  sub-agents, `hrdr run`, `hrdr mcp` and `hrdr acp` do not have the tool. The
  hook absence guard stays as defence for any future path that registers it
  without a frontend.
- Precondition validation is one pure function over a snapshot struct (live
  sub-agent counts, active background/watches, parked waitouts, queued user/peer
  input, held commands, compacting flag, hub-attachment flag, persisted session
  id) so the refusal cases are unit tested without a TUI. The snapshot is filled
  from the TUI's live state in the hook handler before it replies:
  `AgentRegistry` entries (running/retained sub-agents),
  `AgentRegistry::pending_humans(hrdr_agent::MAIN_KEY)` and
  `AgentRegistry::pending_peers(hrdr_agent::MAIN_KEY)` for queued user/peer
  input, `App::queued_commands()` for held commands,
  `App::active_background_tasks_snapshot` and the background task list,
  `App::park_waitouts`, `App::compacting`, `App::hub_client.is_some()`, and
  `App::state().id`. `App::queued_commands()` alone is not enough: it counts
  held commands, not queued user prompts. Accessors the tool cannot see today
  (registry counts, queued input, compaction, hub attachment, session id) are
  provided to the hook handler on the TUI side, not guessed from the tool
  context.

### TUI graceful exit and outcome

- The testable seam is an `App` method that performs the rebirth graceful exit
  (cancel the turn, `reap_cancelled_turn`, `save_on_graceful_exit`,
  `run_session_end_hooks`, record the continuation marker) and returns the
  `RebirthPlan` or an error, comparable to `dispatch_launch_command`;
  `tui::run_loop` only wakes on the request, forwards to that method and
  converts its result into `RunOutcome` (`Exit` or `Rebirth(RebirthPlan)`), so
  e2e tests drive the `App` method without the concrete Crossterm terminal or
  `run_loop`. A save error aborts the rebirth: the session stays open, the error
  is reported, and no plan is returned.
- The rebirth plan carries what `main.rs` needs: the continuation note, the
  resolved session id and the note that the original startup command is dropped.
  The terminal restore and `App` drop happen before `main.rs` receives it, so
  the open-lock is gone before any exec.

### Persisted continuation and explicit resume

- `SessionState` (`crates/hrdr-agent/src/session/state.rs`) gains a
  serde-defaulted one-shot `continuation: Option<...>` holding the note, absent
  by default so older files load and a normal save writes no key. It survives
  the `save_on_graceful_exit` write, is read when the session is adopted at
  startup, and is cleared before/after the continuation turn so it can never
  replay.
- Startup gains an explicit resume-by-id path for the internal rebirth target:
  today `hrdr_tui::run` only auto-resumes the latest session for the cwd
  (`App::spawn_auto_resume` → `open_latest_session_for_cwd_tail_first`), while
  `/resume` uses `resolve_session` and `App::apply_session`. The rebirth path
  resumes the exact id (failing loudly if it is missing or busy — never falling
  back to a fresh session or the latest one), shows the rebirth notice, and
  submits the note as the continuation turn through the existing startup-command
  submission path (`hrdr_tui::run`'s `command` argument / the TUI's submit
  path), with the original startup command ignored.
- The in-flight `rebirth` tool call must not leave a dangling call in the saved
  message history. `save_on_graceful_exit` sets `turn_in_progress = false`, so
  `SessionState::restored()` skips `repair_dangling_tool_calls_with_reason`; the
  concrete repair on resume is the turn-start backfill
  (`INTERRUPTED_TOOL_RESULT` in `crates/hrdr-agent/src/turn_loop.rs`), while the
  transcript blocks are closed by `AgentRegistry::end_open_tools` through
  `App::settle_interrupted_turn` during cancellation. The slice that lands the
  TUI path verifies both — the saved `messages` and the transcript after a
  cancelled rebirth turn — and adds the missing record if the cancel path leaves
  one.

### Relaunch in `main.rs`

- `main.rs` captures the launch argv and environment once, resolves the binary
  (`current_exe()` when the path still exists, else `hrdr` on `PATH`), rebuilds
  argv without the trailing TUI startup-command words (the clap `input`
  positional), and sets `HRDR_REBIRTH_SESSION=<id>` for the child/exec. The new
  process strips that variable after reading it so it does not reach the agent's
  children.
- Unix: `CommandExt::exec` replaces the process in place (same PID, shell waits,
  terminal already restored). No `fork`/spawn-and-wait in the first slice.
- Windows: `#[cfg(windows)]` refuses with a clear “rebirth is not supported on
  Windows yet” message before any save/quit side effect; the TUI preflight
  surfaces that refusal to the tool. Spawn-and-wait is a later change, verified
  on a real console, not claimed here.
- `#[cfg(not(unix))]` outside the explicit Windows arm does not silently
  succeed: the plan-resolution unit returns a clear unsupported error on any
  platform without an exec implementation.

## Slices

1. **Tool, hook and gating.** Add `RebirthHook`/`RebirthRequest`/`RebirthTool`
   and the `ToolContext` field, `Agent::set_rebirth_hook` /
   `AgentRegistry::set_rebirth_hook`, the frontend capability gate in
   `construction.rs`, the pure precondition snapshot/validation function, the
   `note` schema/default, and refusal text that names what is still live. Tests:
   main-only registration, sub-agent absence, headless absence (no capability
   flag), hook-absent refusal, every precondition case (live sub-agents
   running/retained, active background/watches, parked waitouts, queued user
   prompt via `pending_humans`, queued peer input via `pending_peers`, held
   commands, compaction, hub-attached, no persisted id), accepted request path,
   and schema/default. Update `docs/tools.md`.
2. **TUI graceful exit and continue.** Attach the hook in the TUI startup, add
   the `App` rebirth graceful-exit method (the testable seam; `run_loop` only
   forwards it), `RunOutcome::Rebirth`, the one-shot continuation marker in
   `SessionState`, the explicit same-session resume-by-id startup path, the
   visible rebirth notice (showing the new process's `current_exe()` and crate
   version) and auto-continuation submission; have the preflight refuse on
   Windows and on save failure. Tests: e2e against the `App` method with a fake
   hook/outcome (never a real exec) covering request → graceful exit → save →
   lock released → `RebirthPlan`; save-failure leaves the session alive and
   reports; a queued user prompt refuses rebirth and is not lost to the
   composer; marker written once and consumed exactly once; explicit resume of
   that id (not latest) and busy/missing id refusal; continuation note submitted
   as the turn and original startup command ignored; in-flight tool call settled
   by `end_open_tools` and repaired by the `INTERRUPTED_TOOL_RESULT` turn-start
   backfill; the notice carries the new process's binary path and crate version.
   Update `docs/tui.md` and `docs/sessions.md` for the outcome, marker and
   startup resume target.
3. **Relaunch and wrap-up.** In `apps/hrdr/src/main.rs`: capture argv/env,
   binary resolution (`current_exe` exists else `hrdr` on `PATH`), argv rebuild
   without the startup command, Unix `CommandExt::exec`, Windows explicit
   unsupported, `HRDR_REBIRTH_SESSION` consume-and-strip. The TUI shows the
   notice from the new process's own `current_exe()` and crate version;
   `main.rs` only resolves and execs. Tests: plan resolution for existing
   `current_exe`, deleted/replaced path falling back to `PATH`, missing both
   failing clearly, argv rebuild with startup words, unsupported platform error;
   no real exec in the suite. Add the `CHANGELOG.md` `[Unreleased]` entry,
   delete `docs/plan/rebirth.md`, delete the Rebirth line from the backlog
   `Next` list in `docs/backlog/README.md` (the backlog keeps open items only),
   and mark the `docs/plan/README.md` entry done without the link, per
   `AGENTS.md` retire rules; record the manual real-`exec` check in the topic
   docs / commit body (including that Windows is unverified).

## Open decisions

- **Read-only or jailed main sessions:** the settled gate is main agent +
  interactive frontend (the restart itself writes nothing). A read-only main
  session keeps `rebirth` (`read_only()` is true); a jailed main session does
  not get it, because `cap_to_jail_set` keeps only `JAIL_TOOLS` and `rebirth`
  stays outside that boundary, as `ask` does. A TUI session that runs jailed
  therefore has no `rebirth` tool, and slice 2 must not assume one is present.
- **Windows relaunch:** deferred beyond this plan — spawn-and-wait needs
  verification on a real console, and the first slice only refuses clearly.
- **Continuation wording:** the default note is settled; whether a user-config
  default is wanted later is not part of this plan.

## Verification

Each slice runs the light gate for touched crates (`cargo fmtv --check`, clippy
`-D warnings` for the touched crates, package tests, rustdoc) plus the full
workspace gate at batch end: the leak guard, the wasm32 `hrdr-transcript` check
if touched, the Linux gates from `.github/workflows/ci.yml`, and
`npx --yes prettier --write` on touched Markdown. Gates omitted locally and why:
`npm test` (hub PWA, `.github/workflows/ci.yml`) is omitted only when the hub
PWA/transcript output is untouched; native macOS and Windows
`cargo build --locked -p hrdr` (`.github/workflows/ci.yml`) are CI-only here;
slice 3's `#[cfg(windows)]` code is checked from Linux with the windows-gnu
clippy cross-check from `docs/release.md`
(`cargo clippy --target x86_64-pc-windows-gnu --workspace --all-targets --all-features --locked -- -D warnings`,
which never links, so Windows runtime behaviour stays unverified). Every new
check is proved red before being trusted: precondition refusals (including
queued user prompt and hub-attached), hook-absent refusal, save-failure keeps
the process alive, the continuation marker is consumed once, explicit resume
picks the named id and not the latest, the lock is released before the plan is
returned, and argv resolution/rebuild reject bad input. No new dependencies;
Windows stays unverified and unsupported in the first slice.

## Non-goals

- No self-update or network download of binaries; the agent runs `cargo install`
  itself and then calls `rebirth`.
- No rebirth for headless `hrdr run`, `hrdr mcp` or `hrdr acp` sessions.
- No support for hub-attached TUI sessions: the preconditions refuse them, and
  hub re-registration after restart is out of scope.
- No new dependency and no general process supervisor; the first slice is a
  single Unix exec path with an explicit Windows refusal.
