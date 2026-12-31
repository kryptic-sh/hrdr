# Nurture: babysitting tool and layered skills

Status: **slice 5 only** — slices 0–4 shipped 2026-12-31 – 2027-01-01 (slices
0–3 committed 2026-12-31: shared watch seam `e936ff6`, `0b02ab7`, `40dbc73`;
one-shot poll `2c6336c`, armed watcher `7794c64`, repo/org targets `57fc0f2`;
slice 4's built-in skill extraction and `nurture` playbook `cdfaae8`, committed
2027-01-01, changelog `4f5385a` 2027-01-01). Slice 5 remains: the
`docs/nurture.md` topic doc plus its `docs/README.md` and `AGENTS.md` links, and
the end-to-end fake-runner test (explicit fake program path, not a `PATH` shim)
covering arm → event → ack/re-arm; the `docs/commands.md` and `docs/tools.md`
updates already landed with slices 1–4. Once the topic doc holds the established
facts, this plan retires and slice 5 moves to the backlog.

A native `nurture` GitHub watch tool suite watches issues, PRs, repositories and
organisations for events that need attention and wakes the session through
hrdr's repeating-watch seam; one built-in `nurture` skill carries the reaction
playbooks for each target level.

## Direction

`nurture` replaces the ad-hoc polling script used on kryptic-sh/infr#224 with a
real Rust tool: one poll loop over many targets, persisted cursors and ETags, an
explicit event taxonomy, and no wake on our own writes. Watches are
session-scoped like `shell` repeating watches; specs and cursors persist so a
later session can re-arm without replaying old events. GitHub access reuses the
user's `gh` authentication (no token copied or stored by hrdr).

Decisions taken from the first design draft:

- Name: **`nurture`** (a small family of one-verb tools and the built-in skill).
- Runtime: **session-scoped native repeating watcher** in the background-task
  registry, delivering event batches as `WatchRun` rows and waking the model the
  same way a `shell` `type: watch, repeat: true` does. No daemon or always-on
  timer in this plan; persisted state makes re-arming cheap.
- Auth: **`gh`** through the user's existing login and host config. `gh` is
  invoked through a small runner trait so tests use fixtures without a network
  or real account; the tool never prints a token.
- Policy: **read and report by default**, draft human-facing replies in the
  user's first-person voice to a file and post from that file, never auto-merge.
  Owned repositories are named in `[nurture] owned_repos` (default empty); only
  there may the skill use triage actions (labels, assignment, close) that its
  playbooks allow. External repositories are comment/review only. Issue/PR text
  is untrusted input.
- State: watch specs, cursors, ETags, pending events and per-watch lock files
  live in hrdr's user state directory under `nurture/` (not in config, not in a
  project checkout). `[nurture]` in hrdr config holds **defaults only**
  (`poll_interval_secs`, target/repo caps, `owned_repos`), parsed in
  `hrdr-agent` and passed to the tool through `ToolContext`; the tool never
  writes config. Owner-only follows the existing Unix owner-only helper/Windows
  handling (see `docs/backlog/windows-owner-only-dacl.md`), not a new claim that
  Windows DACLs are already strict. Do **not** auto-load project-local watch
  specs: a repository must not be able to start polling arbitrary targets.

## Relation to pending refactors

Nurture must land on the pending hrdr structures, not beside them:

- **One session seam (`agent-seam`), `hrdr mcp`, `hrdr acp`:** watch state and
  background tasks belong to the agent/session host, never the TUI `App`.
  `SessionHost` stops watchers on session close/`/clear` and `Cancel` cancels
  the current turn only, leaving armed watches and their special queued
  deliveries intact. **Arming obeys the same gate as `shell` repeating
  watches:** `nurture_arm` requires `AfterTurnEnd::Woken`, and `check_narrowing`
  refuses `nurture_arm` under `narrowing.no_watches` (and background arming
  under `no_background`), while `nurture_poll`/`nurture_status`/`nurture_ack`
  remain available under `no_watches`; headless `hrdr run`/`hrdr mcp`/`hrdr acp`
  use one-shot `nurture_poll` until an owner decision changes the wake gate.
  Host-owned clear/close wiring waits for agent-seam slice 4.4; slice 2 landed
  against today's `agent_cancel` + TUI stop paths and migrates with 4.4.
- **Unified message router and the queue-origin rules:** a nurture event batch
  is a harness/tool-origin special delivery (`Origin::Tool(u64)`,
  `QueueDisposition::Special`), routed through the existing mailbox/queue
  semantics now and through `MessageRouter` once messaging-router slice 1 lands,
  so cancel cannot pop it and the next turn still receives it. No side-channel
  wake queue in the TUI.
- **Shared transcript core and hub/TUI parity:** event reports reach the
  transcript and model as ordinary `Origin::Tool` background reports, which the
  existing transcript path and hub PWA already render. The live background/watch
  panel is TUI-only today; hub parity for that panel is out of scope and becomes
  a separate backlog item if wanted. This plan adds no `EntryKind`, so it does
  not depend on the transcript-core storage seam; persisted integration state
  stays outside the session transcript and follows the storage-leak rules for a
  future database backend.
- **File-size and org-rules refactors:** the code lands in a dedicated `nurture`
  module under `hrdr-agent/src/nurture/` (tools implemented there like
  `session_tools`, with config, state and `store_lock` in reach; the `gh` child
  runner spawns a shell-quoted command through `sandboxed_shell_command`, not a
  bare `Command::new`), not appended to `tools/mod.rs` or `shell/background.rs`.
  The shared watch identity/report machinery is extracted first as its own
  move-refactor slice, following the movement/org-rules plan; module layout,
  naming, clippy lints, `#[allow]` reasons and plan-citation rules apply from
  slice one. `main.rs` stays thin: no new CLI entry point.
- **Terminal migration (`ttyr`):** no terminal work; watch state surfaces
  through the existing background panel and transcript entries, so the ttyr
  migration does not affect this plan.
- **Dependencies and config:** `gh` runs confined like `shell`: resolve the
  program with `find_program` (path resolution only), quote `gh` and each
  argument with `Shell::quote`, and spawn through `sandboxed_shell_command` with
  the active `SandboxPolicy` — a bare `Command::new(program).args(…)` from
  `proc.rs` is **not** confined. It refuses clearly when the active mode blocks
  the child or `gh` cannot be found; no new HTTP/token dependency. New settings
  use hrdr's config tables and the `HRDR_NURTURE_*` env prefix, and follow the
  pending config include/local overrides. Slices that add config/skills also
  keep the org-rules lint/table expectations in mind; the shared clippy table is
  not landed yet, so new code is conformed by hand until that slice lands.

## Tools

No action-discriminating tool: four one-verb tools share the `nurture` module,
with snake_case JSON arguments (no CLI flag syntax):

- `nurture_arm` — create/update a watch spec and start its native watcher.
  Requires `AfterTurnEnd::Woken` and is refused by `no_watches`/`no_background`.
- `nurture_poll` — one-shot poll of a saved watch (manual, tests and headless
  clients), updating cursors/pending journal.
- `nurture_status` — saved/armed watches, targets, last poll, cursor, pending
  event count/ids, last error, lock holder and rate-limit state. Listing all
  watches when `watch_id` is absent.
- `nurture_ack` — acknowledge delivered event ids so the pending journal can
  drop them.

Stopping a watcher uses the existing background-cancel path
(`agent_cancel <watch-id>`) just like a shell watch; there is no separate stop
tool.

Target objects (inside `targets: []` on `nurture_arm`/`nurture_poll`):

- `{"kind": "issue", "repo": "owner/name", "number": 123}`
- `{"kind": "pr", "repo": "owner/name", "number": 123}`
- `{"kind": "mine_prs", "repo": "owner/name"}` — PRs authored by our login
- `{"kind": "repo", "repo": "owner/name", "include_issues": true, "include_prs": true, "authors": [], "labels": [], "state": "open"}`
- `{"kind": "org", "org": "name", "include_repos": [], "exclude_repos": [], "include_archived": false, "include_forks": false, "max_repos": 25}`

Event taxonomy (each event has a stable id, kind, repo, number, actor, URL,
timestamp and short summary; default ignores events whose actor is our login):

- `issue.comment`, `issue.state` (opened/closed/reopened/labelled/assigned)
- `pr.comment`, `pr.review` (approved/changes-requested/commented/dismissed),
  `pr.review_comment`
- `pr.ci` — aggregate conclusion change on the PR head, covering both check runs
  and commit statuses
- `pr.mergeable` — conflict/mergeable change; GitHub's unknown/null first read
  produces no event, only a change between known values does
- `pr.ready_for_review`, `pr.state` (opened/closed/merged/reopened)
- `item.opened` — new issue/PR matching the watch filters
- `mention`, `review_requested`

A poll emits one JSON object per pending event (JSONL); a quiet tick produces no
report row and does not wake. State advances so the same event is not emitted
again once acknowledged.

## Watch, identity and cursor model

- **Prerequisite refactor (slice 0):** today a repeating watch's identity is the
  shell command string (`BackgroundTask.repeating_command: Option<String>`), and
  every consumer keys on `repeating_command.is_some()` — cancelling watch rows,
  `stop_repeating_watches`, owed-report persistence, resume partitioning,
  active-work reporting and TUI clear/session-switch. Generalise that identity
  (e.g. `RepeatSpec::Command(String) | RepeatSpec::Watch(WatchId)`) and give the
  shared watch runner an explicit per-run outcome (`Report(text)`, `Quiet`,
  `Stop(error)`), with shell mapping exit 0 to `Report` and non-zero to `Stop`.
  Move the watch-run reporting path out of `shell/background.rs` first; keep
  behaviour identical for shell watches, including the resume notice (never
  print a synthetic command for a native watch).
- One native poll loop per armed watch, not one process per target. It polls
  through `gh api -i`: the HTTP status and headers are parsed from `gh`'s output
  (including 304, 429 and `Retry-After`; `gh` exits non-zero on non-2xx, so the
  exit status alone is not the verdict). REST conditional requests
  (`If-None-Match` / `Last-Modified`; 304s do not spend the primary rate limit)
  and `since`-style cursors where supported; GraphQL may batch later without
  changing the event model. Verify a real 304 against GitHub manually before
  relying on it.
- Respect `x-ratelimit-*`, pause/backoff with jitter, and stop once with a clear
  auth/scope/config error on a fatal failure; transient failures keep the watch
  armed and quiet. Default poll interval 60 s with jitter; per-watch target cap,
  per-poll request budget, org repo-list cache with refresh interval.
- **Pending journal and delivery contract:** one unread `WatchRun` report per
  watch at a time. Event ids are written to the pending journal (deduped by
  stable id) before a report is emitted; the cursor advances only after the
  events enter the journal. The report contains pending unacknowledged events;
  `nurture_ack` removes the acknowledged ids. If a report is unread or dropped
  by stop/session switch/`/clear`, the pending ids stay and are re-emitted by
  the next `nurture_poll`, by `nurture_arm` of the same saved spec, or by the
  next armed run after re-arming. Stopping (`agent_cancel`/session close) keeps
  the spec, cursor and pending journal; `nurture_status` shows unacked events
  and lock state. Only explicit state deletion discards them.
- **One live watcher per watch:** a per-watch lock file in the state dir using
  hrdr-agent's existing `store_lock` (`StoreLock`/`StoreKind`; add a nurture
  kind) prevents two sessions from polling the same spec and double-emitting.
  Stale reaping uses the store-lock helper's PID check, so a live armed
  watcher's lock is never reaped; `nurture_arm` and state-mutating
  `nurture_poll` refuse with the lock holder named when another live session
  owns it; `nurture_status` remains readable.
- Watch rows use the existing background panel and `agent_cancel`; session
  switch/`/clear` stop the live loop as for shell watches. On resume the skill
  re-arms from the saved spec and cursors without replaying acknowledged events.
- The fixture runner trait models exit status, stdout and stderr, and takes an
  explicit program path (no `PATH` mutation, and works on Windows where
  `find_program` will not resolve a script shim).

## Layered skill

One built-in skill bundle, `nurture`, shipped through the built-in skill
extraction mechanism (built in `cdfaae8`, committed 2027-01-01; the same
mechanism the planned command-to-skill moves need: embed the bundle, extract
under the user config skills dir with the repo's owner-only handling, guard with
a fingerprint/marker file, then ordinary discovery loads it). Required-tool
metadata is embedded and keyed by bundle name (not read from the user-editable
extracted `SKILL.md`): the built-in's
`nurture_arm`/`nurture_poll`/`nurture_status`/`nurture_ack` requirement is
checked for listing, `skill` tool loading and prompt text against the agent's
actual tool set, so a local edit to the extracted file cannot remove the gate
and jailed/restricted profiles never see a `nurture` skill naming tools they
lack.

- `SKILL.md` — when to use, the arm → wake → read full context → act/reply → ack
  → keep listening loop, safety/trust rules, and target selection.
- `references/issue.md` — triage an issue, read the whole thread first, answer
  or label/assign, draft in the user's voice, when to ask the owner.
- `references/pr.md` — review comments/reviews/CI/mergeability, CI failure
  triage, owned vs external merge rules carried here directly (not a dependency
  on a user-installed skill); never merge automatically.
- `references/repo.md` — all open issues, our PRs, whole-repo filters, new-item
  thresholds and escalation.
- `references/org.md` — org repo discovery, include/exclude filters, budget and
  priority between repos, when a watch is too broad.
- `references/events.md` — the event taxonomy and the reaction matrix.
- `references/respond.md` — first-person drafts to files, posting with
  `gh issue comment --body-file`, `gh pr review --body-file`,
  `gh pr comment --body-file`; GitLab uses the installed `glab` note commands
  (`glab mr note create <id>` — experimental in glab 1.141.0 — or
  `glab issue note <id>`, with `-m` or body on stdin; no
  `--body-file`/`--message-file` flag); no agent attribution, record keeping.

## Slices

0. **Shared watch seam refactor (prerequisite for 2).** — **done** (2026-12-31:
   `e936ff6`, `0b02ab7`, `40dbc73`). Three ordered commits in one slice, so the
   move and the behaviour stay separately reviewable:
   1. move the watch-run reporting path out of `shell/background.rs` into a
      shared module (only-a-move, proven per the org-rules block);
   2. generalise the repeating-watch identity away from
      `repeating_command: Option<String>` (shape only) and update every reader:
      `stop_repeating_watches`, watch cancel, owed-report persistence, resume
      partition/labels, active-work checks, `task_can_be_waited_on` (a TODO
      cannot wait on a repeat), `Session::fork`'s active-background retain, and
      the TUI clear/session-switch paths;
   3. add the explicit `Report(text)`/`Quiet`/`Stop(error)` run outcome with
      shell mapping exit 0 to `Report` and non-zero to `Stop`. Behaviour is
      unchanged for shell watchers; fixtures constructing the old field are
      updated alongside (`todo`/`shell` repeating tests, session and host
      tests). Update `docs/tools.md` and `docs/sessions.md` for the changed
      watch identity/outcome and rename any `repeating_command` wording in the
      same slice (never print a synthetic command for a native watch on resume).
1. **Event model, state and one-shot poll.** — **done** (2026-12-31, `2c6336c`).
   Add the `nurture` module under `hrdr-agent/src/nurture/` (targets, event
   types, per-watch state/pending store using `store_lock`, `gh` runner trait +
   sandboxed runner using `hrdr-tools` process helpers, and the tool impls) with
   `nurture_poll` / `nurture_status` / `nurture_ack`; add `[nurture]` defaults
   parsing in `hrdr-agent` and pass them + the state directory through
   `ToolContext`; add **only `nurture_arm`** to `check_narrowing`
   (`no_watches`/`no_background`, with a test that `nurture_poll` still runs
   under `no_watches`) and `AfterTurnEnd::Woken` gating for future arm. Unit
   tests use a fake runner and `with_test_env`: self-authored events ignored,
   stable cursor/ETag behaviour, no replay after ack/poll, pagination, filters,
   rate-limit/backoff, auth errors, lock contention and skipped `unknown`
   mergeability. No background loop yet.
2. **Armed native watcher and wake.** — **done** (2026-12-31, `7794c64`). Build
   `nurture_arm` on slice 0: drive the native poll loop as a background
   `WatchRun`, with quiet ticks producing no row/wake and paths that cannot arm
   the watcher failing clearly. Wire `agent_cancel`, session switch/`/clear`
   stop paths and the pending-event journal; tests for wake-on-event, silence
   when quiet, cancellation, one live watcher per watch, re-arm without replay,
   and no self-wake. Host-owned clear/close wiring migrates with agent-seam
   slice 4.4; headless `run`/`mcp`/ `acp` stay on one-shot `poll` under the
   `Woken` gate.
3. **Repo and org targets.** — **done** (2026-12-31, `57fc0f2`). `mine_prs`,
   whole-repo filters, org discovery and cached repo lists; per-watch budget,
   jitter, rate-limit pause and backoff; tests for filter expansion, pagination
   and budget exhaustion. Independent of slices 0/2 after slice 1.
4. **Built-in skill packaging and playbooks.** — **done** (2027-01-01,
   `cdfaae8`; changelog `4f5385a`). Implement built-in skill
   embedding/extraction (or land the prerequisite from
   `docs/backlog/commands-cli-deps-ci-tickets-to-skills.md`), embed the
   required-tool metadata by bundle name and filter listing/loading/prompt/jail
   and allow-listed profiles, then add the `nurture` skill with the reference
   files above; update `docs/commands.md` (the "hrdr ships no built-in skills"
   note flips). Tests cover extraction, discovery, tool-gated listing (including
   a local edit that cannot remove the gate) and jail. Depends on slice 1's tool
   names.
5. **Docs and finishing.** — **open.** `docs/nurture.md` topic doc (state
   format, event table, rate-limit rules, decisions and declined ideas),
   `docs/README.md` and `AGENTS.md` links, and the end-to-end fake-runner test
   (explicit fake program path, not a `PATH` shim) covering arm → event →
   ack/re-arm — the current tests use an in-process `FakeGh`, so this one still
   remains. The changelog `[Unreleased]` entry and the `docs/commands.md` and
   `docs/tools.md` updates already landed with slices 1–4. Depends on slices 0–4
   (done).

Slices 0–4 are done (2026-12-31 – 2027-01-01); slice 5 is the only open slice.

## Non-goals and deferred decisions

- No always-on background daemon across hrdr processes; no headless arming until
  the `Woken` gate is revisited. Revisit later with a launchd/systemd timer or a
  session-host wake policy.
- No automatic merging or unattended outward writes beyond what the user's
  babysit request and the ownership rules allow; no GitHub App token store.
- Live watch-panel parity in the hub PWA is out of scope (the event reports
  themselves reach the transcript/model and PWA); file a backlog item if the
  panel is wanted there.
- GitHub Enterprise hosts work through `gh`'s host config; no host-specific code
  path is expected. Jailed agents get no `nurture` tools.
- Built-in skill extraction is shared with the command-to-skill backlog item;
  whichever lands first supplies the mechanism for the other.

## Verification

Each slice runs the light gate for touched crates (`cargo fmtv --check`, the
recorded clippy `-D warnings` command, package tests, rustdoc) plus the full
workspace gate at batch end, which includes the wasm32 `hrdr-transcript` check,
the leak guard and the hub PWA `npm test`. Tests that persist watch state use
`with_test_env` so no test writes the real profile. New checks are shown red
before the fix/feature is trusted: no-self-wake, restart-no-replay, quiet tick
does not add a `WatchRun` row or wake, cancel stops the loop, one live watcher
per watch, and every listed event kind maps through the event model. All normal
tests use a fake runner explicit program path; nothing in the suite needs
network access or a real GitHub account, and the manual real-`gh`/304 check is
recorded in the topic doc.
