# Architecture

How hrdr's crates divide the work, the rules that keep them that way, and the
refactors already weighed and declined.

## Design

- **Provider-agnostic client.** Speaks clean OpenAI chat-completions with native
  `tools`/`tool_calls` and SSE streaming, plus a **native Anthropic Messages
  API** backend (auto-selected for `api.anthropic.com`) that translates the same
  internal history to Claude's wire format — unlocking native prompt caching.
  The server owns chat-template application; hrdr only ever sends structured
  `messages[]` + `tools[]`.
- **A deliberately small tool set.** File and search tools: `read`, `write`,
  `edit`, `replace` (project-wide substitution with a diff and a `dry_run`),
  plus `grep`, `find`, `ls`, `tree` only in `jail` mode. Execution and task
  tracking: `shell` (outside `jail`; read-only profiles keep it, under the
  `read` sandbox, OS-confined where a backend exists), `todo_list`,
  `todo_create`, `todo_update`, `goal_set`, `goal_show`, `goal_pause`,
  `goal_resume`, `goal_clear`, `fetch` and `search`
  (`ToolRegistry::with_defaults_inner` in `crates/hrdr-tools/src/registry.rs`).
  The agent also registers delegation, session, memory and harness tools
  (`agent`, `models`, `agent_usage`,
  `agent_cancel`/`agent_release`/`agent_peer_access`, `memory_*`,
  `session_list`/`session_message`, `ask` when enabled, `command` to load
  reusable procedures — see [Commands](commands-guide.md#commands) — and
  `skill`), and any MCP-server tools. More tools is not more capability, it is
  more to choose between on every turn: a dedicated tool earns its place only
  when it carries a guarantee the shell cannot — atomicity, a harness invariant,
  or something with no shell equivalent. So `move`/`copy`/`delete` are
  `mv`/`cp`/`rm` (guardrail-checked), `grep`/`find`/`ls`/`tree` are `rg`/`ls` in
  one call outside `jail` (`JAIL_ONLY_TOOLS` removes them everywhere else),
  `watch` is ending your turn, and the LSP `definition`/`references`/`rename`
  lookups are gone (2 calls in 9,350 — available and ignored). `jail` has no
  shell at all and holds only `JAIL_TOOLS` (`read`, `grep`, `find`, `ls`,
  `tree`). `shell` output keeps **credential/secret files** out of the
  transcript, so a broad `rg -n token .` cannot spill `.env` into the model's
  context. Writes are confined by a **sandbox that is on by default** — a path
  guard on the file tools plus kernel confinement for shell children (Landlock
  on Linux, Seatbelt on macOS; on Windows, Low integrity in `read` mode only,
  with `write`-mode shell commands unconfined and a session notice) — while
  reads stay broad by design (see [Sandbox](sandbox-guide.md#sandbox)).
  Token-bounded outputs and line-numbered reads for precise edits — and when
  `shell` output overflows, the **full** result is saved to a per-session temp
  file and the model is pointed at it instead of losing the overflow. The
  `shell` tool is presence-aware: it offers only shells that run here — `bash`
  (Git Bash on Windows) by default, plus PowerShell on Windows and POSIX `sh`
  elsewhere (`sh` on Windows only when Git Bash is absent) — and the prompt
  names each one with its syntax rules.
- **Pluggable input discipline.** Default is a plain, claude-style input (always
  typing; `Enter` sends, `Shift+Enter` / `\`+`Enter` insert a newline, `Ctrl+G`
  opens `$EDITOR`, readline-ish `Ctrl+A`/`Ctrl+E`/`Ctrl+W`). `--vim` swaps in a
  real [hjkl](https://github.com/kryptic-sh/hjkl) vim editor. Both are
  `EditorEngine` impls behind an **FSM-agnostic** seam, so a future hjkl
  VSCode/Helix discipline drops in with zero churn.
- **Sectioned system prompt.** Assembled from markdown fragments compiled in
  with `include_str!` plus runtime-built sections (commands, environment,
  sandbox), pushed least-volatile-first so the cached prompt prefix stays stable
  across agents.

## Workspace

| Crate                  | Role                                                                              |
| ---------------------- | --------------------------------------------------------------------------------- |
| `hrdr-llm`             | OpenAI-compatible client: types, streaming, tool-call assembly.                   |
| `hrdr-tools`           | The tool set + registry.                                                          |
| `hrdr-transcript`      | Transcript model + event reducer, model-facing wrappers; pure, builds for wasm32. |
| `hrdr-transcript-wasm` | `wasm-bindgen` JSON bridge over `hrdr-transcript` for the hub PWA (unpublished).  |
| `hrdr-agent`           | The agent loop + system-prompt assembly.                                          |
| `hrdr-editor`          | FSM-agnostic hjkl embedding (`EditorEngine` seam).                                |
| `hrdr-app`             | UI-agnostic app core: shared slash commands, sessions, status.                    |
| `hrdr-tui`             | Ratatui UI: transcript + vim input pane, live streaming.                          |
| `hrdr-test-support`    | Test-only ctor isolating `$HOME`/XDG roots for test binaries (unpublished).       |
| `hrdr`                 | Binary: TUI by default, `hrdr run <task>` for headless.                           |

## Crate ownership

- **hrdr-agent owns ALL agent logic; hrdr-app is only agent↔TUI glue.** Every
  agent, main or sub, runs the same codepath — no special-casing, no parity
  forks. Do not ask "how should sub-agents behave"; they behave exactly like the
  main agent because it is the same code.

- **The transcript model lives in `hrdr-transcript`** (`Entry`, `EntryKind`, the
  `apply_event` reducer over stamped `Event`/`EventBody`, the transcript
  queries): a pure crate that also builds for wasm32. hrdr-agent re-exports it
  and folds `AgentEvent`s into it through `AgentEvent::as_transcript`.
  `hrdr-transcript`'s `wrapper` module is the only place that writes or strips
  the `<untrusted-content-…>`, `<verified-agent-message-…>` and
  `<session_lists>` framing; `hrdr-tools` generates the nonces.

## Terminal-only

- **hrdr is terminal-only.** Decided 2026-08-02 by the owner: the web server,
  the browser SPA and the desktop/mobile shell are removed, not deferred. The
  TUI (plus `hrdr run` for headless) is the whole frontend surface today; the
  frontends will be the TUI, `hrdr run`, `hrdr mcp`, `hrdr acp` and the hub PWA
  over [agent-seam](plan/agent-seam.md)'s one session seam once it lands; none
  of them owns its own agent or session host.

## Threading

- **Threading: the TUI stays the root task on the main thread**, blocking tool
  work belongs on `spawn_blocking`, and the whole-turn agent mutex stays (the UI
  works around it with `try_lock`).

## The transcript model

- **Only the `AgentEvent` fold persists in a transcript, as raw records.**
  User=`Steered`, Assistant=`Text`, `Reasoning` text, tool args+results, agent
  `Notice`→System. Frontend-pushed _chrome_ is not persisted — slash-command
  System output, `/diff` output, per-turn Stats, Header — it is display-only,
  not context, and not needed to resume. Display cleaning is planned as a
  projection of those raw records, not a rewrite of stored data
  ([transcript-core](plan/transcript-core.md) display slices).

- **Thinking time is persisted from event stamps** (2026-12-29):
  `Reasoning.took_ms` is computed from the canonical `(seq, at_ms)` stamps on
  durable transcript event lines (the next event's `at_ms` minus the thought's
  opening `first_at_ms`), live and restored alike; framing lines carry no
  canonical stamp, and a legacy file written before the change folds with
  `took_ms` `None` (settled to `Some(0)` on restore, so restored thoughts do not
  spin) ([transcript-core.md](transcript-core.md#stable-identity-and-time)).

- **A session host's event log is a bounded window, not a store.** Cursors count
  every event ever pushed; the oldest are dropped, streamed output apart from
  turn and ask events, and a reader that fell behind gets `missed_events`.
  `hrdr run`, the one reader of its log, is never dropped on. The durable record
  is the transcript file. The agents' own logs are for panes to replay, so a
  host without panes keeps none.

- **`AgentEvent::Notice` never reaches the model.** The channel that reaches the
  model is a note appended to the round's last tool result — the shape the
  round-budget warning, the repeat nudge and the truncation warning all share.

## Turn loop

**From the 2026-08-06 correctness pass:**

- `Agent::run`'s round loop (`turn_loop.rs`) — `max_steps` is no longer a hard
  per-turn cap: every delivered steer resets the round budget, so sustained
  steering (or a held key) keeps the turn alive indefinitely; the cap only binds
  once steers stop. Deliberate and test-pinned, but the meaning changed.

- **The test nudge stays advisory** (deferred by the owner, 2026-12-21). It
  fired 3/3 in one session and was obeyed 1/3; giving it teeth (escalating, or
  gating the turn's end) waits for evidence. Trigger: a session where an ignored
  test nudge let an untested change reach a commit or a report of done.

- **A panicking tool waits for its batch siblings before the turn ends**
  (2026-08-04 dispatch change; accepted 2026-12-23). `run_tool_batch` spawns
  each call as its own task and resumes the panic after `join_all`, so a
  panicking call's `panicked` outcome is delivered only once every sibling in
  the batch has finished; the immediate panics, ordering, streaming, timeouts
  and cancel outcomes are unchanged, only a long sibling delays the report. An
  abort-siblings-on-first-panic join (`FuturesUnordered`) was declined.

## ACP agent mode

`hrdr acp` (hrdr speaking ACP as a server over stdio so ACP clients drive it) is
planned in [hrdr-acp](plan/hrdr-acp.md), after the display clean-up of
model-only wrappers and the event sequence and time work, which shape the text
and events it sends. It is a translator over the one session seam
([agent-seam](plan/agent-seam.md)), not a second session host. hrdr speaks ACP
only as a client today (`crates/hrdr-agent/src/acp/`, driving `claude-acp`,
`codex-acp` and the rest). It reuses the client's protocol types in
`acp/protocol.rs` and adds `initialize` (capabilities, auth methods),
`session/new` / `session/load` mapped onto hrdr sessions, `session/prompt`
streaming `session/update` (message and thought chunks, tool calls with status
and diff content, plan from the todo list, usage), `session/cancel`,
`session/request_permission` for guardrail asks, and config options from an
hrdr-owned allow-list. hrdr decides sandbox, trust and `max_cost`; a client can
only narrow policy.

## No migration before 1.0

- **No migration or back-compat fallback before 1.0.** Clean breaks; delete
  old-format fallback code when you find it. One exception: old per-cwd project
  folders (sessions and project memory) are adopted from the earlier slug
  scheme, at startup and on resolution — see [sessions.md](sessions.md).

## Seams done right

Seams already done right, worth copying rather than reinventing: `Shell`
(`tools/shell/interpreter.rs`), `EditorEngine` (`hrdr-editor`, trait + impls
with zero call-site branching), `Transport` (`mcp/types.rs`), `ModelRef`,
`ChatErrorKind`, `proc::ProcessGroup`.

## Declined refactors and dedups

**Dropped as not-tidy:** `agent_dirs`/`command_dirs` and
`read_dir_profiles`/`discover_commands` shape differences (change for different
reasons); the `sandbox.rs` `home_dir` copy (wrong dependency direction); the
`split_whitespace().join(" ")` idiom; `sandbox/backend_windows.rs`
`low_integrity_args`'s `#[cfg_attr(not(windows), allow(dead_code))]` is a
Windows-only backend in real use.

- **Slash-command dispatch is mirrored** between `hrdr-tui/src/app/commands.rs`
  and `hrdr-app/src/commands/dispatch.rs`. Intentional: the TUI handler
  intercepts TUI-only commands (`edit`, `reload`, `goto`, `find`, `next`/`prev`)
  then falls through to the shared dispatcher. `CommandHost` is the DRY
  mechanism; the split is explained at the call site.

- **Two project-dir walks** — `commands.rs::command_dirs` and
  `prompt.rs::gather_agent_docs` both walk cwd → `/` plus XDG dirs. **Now both
  in `hrdr-agent`** (they were split across crates when this was first judged),
  so a shared iterator is cheaper than it was; still ~15 lines each with
  diverging payloads (command dirs vs `AGENTS.md`), so still judged borderline
  over-engineering. Re-examine only if a third walk appears.

- **The `CommandHost` impls** — `TuiHost` and the test hosts `TestHost` and
  `RouteTestHost`. The trait is the shared mechanism; the test hosts share some
  trivial no-op bodies, but the login host carries login-specific state. A
  shared test base would remove a few no-ops for very little gain.

- **Secret-file write/edit guards are tailored, not shared.** `write.rs` and
  `edit.rs` each `bail!` with their own message ("refusing to write…", "refusing
  to edit…"). The structure repeats; the wording is deliberately specific and
  meaningful to the model. The read side (`guard_secret_read`) is already
  shared.

- **`AgentEvent` is matched in two places** — `transcript.rs`'s shared
  `apply_event` fold and `transcript_log.rs`'s `from_event` projection — but
  they build different artifacts (live TUI transcript vs serializable record).
  Not a fork.

- **`lsp.rs` and `mcp/client.rs` spawn without `proc::spawn_group`.** They hold
  `Option<ProcessGroup>` in long-lived fields, rely on the guard's `Drop` with
  documented field ordering, and never kill explicitly — the `GroupKill` handle
  would be dead weight.

**Deliberate mirrors checked and left alone** (tidy pass 2026-08-06) —
`render_unfinished_todos` vs `render_todos` (outputs genuinely differ;
acknowledged in a comment); `unix_millis` vs `unix_now` (different units);
hand-rolled Levenshtein in `models.rs` (justified as not worth a dependency);
`usage_key` via `ModelRef`'s Display (would canonicalize providers and change
store keys — NOT behavior-identical); `cached_body` vs `cached_block` (different
maps/types, a generic is more machinery than it removes); `PlainEngine::paste`
override (deliberately more efficient than the default);
`ProcessGroup`/`GroupKill` two-wrapper design; `mcp::parse_sse_for_id` with its
explained `#[allow]`.

**Dropped by the 2026-08-05 tidy pass:** the `sandbox.rs` `home_dir` copy (wrong
dependency direction — already recorded), the `now_ms` one-line delegations in
`oauth`/`chatgpt_models`/`login`, the `ui/modals.rs` picker-renderer shape (each
differs in fields/dimensions; extraction speculative).

**Dropped as not-tidy:** `confirm_identity_with`/`Entitlements` re-export
(deliberate DI seam, same shape as `ask_to_trust`); `split_fence`
`pub`→`pub(crate)` (marginal, lib.rs is the intended surface); `account_digest`
thin wrapper (names a domain concept, many call sites — DRY not indirection);
O_EXCL lock-create loop duplication across
`try_reserve`/`acquire_open_lock`/`StoreLock::acquire` (already declined —
different contention/error policies); `digest_hex` (hrdr-agent) vs
`Attachment::sha256` (hrdr-llm) (different crates); `active_completions` cloning
`Completions` (callers need owned; `Option<&Completions>` conflicts with the
`&mut app` writes in scope); `editor.content()` allocating per cache hit
(perf/API question, out of tidy scope); `spinner_live` vs `in_flight`/`running`
(genuinely different predicates); platform-gated twin fns (deliberate `#[cfg]`
splits, project idiom); `chrome_line` vs `chrome_fragment` (differ: newline vs
flush); `replace_model_choices` inline re-filter (clearer than `refilter()`'s
reset); retry.rs lowercase copies (one-liners across differing input types);
`sha256: Arc<str>` field (deliberate O(1)-clone choice).

- **Test-suite dedups — the rest declined 2026-10-14.** `tui_pty.rs` now reads
  through `common::drain_pty`. Declined: merging `chrome_line`/`chrome_fragment`
  (`apps/hrdr/src/chrome.rs` and `apps/hrdr/src/headless.rs`) — they differ in
  shape (styled head plus unstyled tail plus newline, versus a streamed fragment
  that flushes), so one function would need a flag per caller.

**Dropped (would change behavior):** `is_env_assignment` in guardrails vs
verification accept _different_ syntax; `split_shell_words` deliberately
recovers unterminated quotes where `shell-words` errors; LSP pending-request
correlation vs MCP's — a subsystem refactor, not a tidy.

**Dropped (not proposed):** The per-backend SSE event loops (the `chat_stream`
loops in client/stream.rs, anthropic.rs and codex.rs) share a skeleton but
diverge per dialect (`[DONE]`/mid-stream error objects are OpenAI-only;
`map_event` shapes differ); the drain is already the shared
`sse::next_sse_events`. `BackgroundTask` construction
(`start_background_command` in `tools/shell/background.rs` and
`deliver_watch_run` in `watch.rs`) differs in every field; a 10-arg factory is
not a win. The todo/goal turn-end nudge blocks (in turn_loop.rs's `Agent::run`,
the ones rendering `render_unfinished_todos` vs `render_pending_goal`) are
documented sister backstops with divergent messages and the todo watch. The
session-id threading that mirrors `prompt_cache_key` (`agent_impl/`:
`Agent::new_inner`, `clear`, `set_session_id`, `adopt_resolved`) is explicitly
documented parallel state — same class as 08-30 #5; left alone.

## Dependency gotchas

`toml` 1.0 changed `Value`'s `FromStr` to parse a single VALUE rather than a
document, so `text.parse::<toml::Value>()` fails on any real config with
`unexpected content, expected nothing`; parse a `toml::Table` for a document.
