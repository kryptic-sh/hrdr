# Nurture: GitHub watches and the layered skill

Nurture watches GitHub issues, pull requests, repositories and organisations for
events that need attention and wakes the session through hrdr's repeating-watch
seam. It is four one-verb tools (`nurture_arm`, `nurture_poll`,
`nurture_status`, `nurture_ack`) in `crates/hrdr-agent/src/nurture/`, plus one
built-in `nurture` skill carrying a reaction playbook per target level. Tool
arguments, delivery and narrowing are described in
[tools.md](tools.md#nurture-tools); built-in skill packaging in
[commands.md](commands.md); the required-tool gate in
[security.md](security.md).

## Model and decisions

- **Runtime:** a session-scoped native repeating watcher in the background-task
  registry, delivering event batches as `WatchRun` rows and waking the model the
  same way a `shell` `type: watch, repeat: true` command does. No daemon or
  always-on timer; persisted state makes re-arming cheap.
- **One poll loop per armed watch** (`run_native_watcher` in `watcher.rs`), not
  one process per target. Stopping uses the existing background cancel path
  (`agent_cancel <background_task_id>`); there is no separate stop tool.
- **Auth is the user's `gh` login.** No token is copied, stored or printed; no
  new HTTP or token dependency. `gh api -i` runs through the `GhRunner` trait;
  the real `SandboxedGhRunner` resolves the program with `find_program` (path
  resolution only), quotes the program and every argument with `Shell::quote`,
  spawns through `sandboxed_shell_command` under the active `SandboxPolicy` with
  `GH_PROMPT_DISABLED=1` and `NO_COLOR=1`, and refuses clearly when `gh` is
  missing or no shell is available (`GH_TIMEOUT_SECS` per request).
- **Policy: read and report by default.** Drafts are written to a file in the
  user's first-person voice and posted from that file; never auto-merge.
  `[nurture] owned_repos` (default empty) names the repositories where the
  skill's playbooks may use triage actions (labels, assignment, close); external
  repositories are comment and review only. Issue, PR, comment, review and CI
  text is untrusted input.
- **Gating follows the shell watch seam.** `nurture_arm` requires
  `AfterTurnEnd::Woken` and is refused by `narrowing.no_watches` and
  `no_background`; `nurture_poll`, `nurture_status` and `nurture_ack` stay
  available under `no_watches`. Headless `hrdr run`/`mcp`/`acp` stay on one-shot
  `nurture_poll` until an owner decision revisits the wake gate. All four tools
  register on the main agent only — not jailed agents (they reach the network
  and persist state outside the project), not delegated sub-agents
  (`agent_impl/construction.rs`).
- **Watch state belongs to the session host, never the TUI `App`.** Session
  switch/`/clear` stop armed watches through the shared repeating-watch stop
  path; host-owned clear/close wiring waits for [agent-seam](plan/agent-seam.md)
  slice 4.4, and the current `agent_cancel` + TUI stop paths migrate with it. A
  nurture event batch is a harness/tool-origin special delivery
  (`Origin::Tool(u64)`, `QueueDisposition::Special`) through the mailbox/queue
  semantics now and through `MessageRouter` once
  [messaging-router](plan/messaging-router.md) slice 1 lands, so cancel cannot
  pop it; no side-channel wake queue.
- **Reports are ordinary `Origin::Tool` background reports.** No `EntryKind` is
  added, so nurture does not depend on the transcript-core storage seam, and the
  existing transcript path and hub PWA render events as they are. The hub PWA
  live watch-panel parity is declined (out of scope; a backlog item if wanted).
- **Config holds defaults only.** `[nurture]` (`poll_interval_secs`,
  `max_targets_per_watch`, `max_requests_per_poll`,
  `org_repo_cache_refresh_secs`, `owned_repos`, each with an `HRDR_NURTURE_*`
  environment override) is parsed in `hrdr-agent` and passed to the tools
  through `ToolContext`; the tools never write config. Watch specs, cursors and
  pending events live in the user state directory, never in config or a project
  checkout, and project-local watch specs are never auto-loaded: a repository
  must not be able to start polling arbitrary targets.
- **`main.rs` stays thin:** no new CLI entry point.
- **GitHub Enterprise** hosts work through `gh`'s host config; no host-specific
  code path is expected.

## Watch state format

Everything lives under the state root `<user state dir>/hrdr/nurture`
(`$XDG_STATE_HOME/hrdr/nurture`, else the platform user state directory;
`default_state_dir` in `nurture/state.rs`):

| Path                | Contents                                               |
| ------------------- | ------------------------------------------------------ |
| `watches/<id>.json` | one saved watch: spec, cursors, rate limit, pending    |
| `watches/<id>.lock` | the per-watch `StoreLock` (`StoreKind::NurtureWatch`)  |
| `orgs/<org>.json`   | the org repo-list cache, refreshed on its own interval |

- Directories are created owner-only (`auth::create_dir_owner_only`) and a watch
  file is rewritten atomically (`auth::write_atomic`), owner-only on Unix;
  Windows follows the existing owner-only handling
  ([windows-owner-only-dacl](backlog/windows-owner-only-dacl.md)), not a new
  claim that Windows DACLs are already strict.
- A watch id is 1–64 characters of ASCII letters, digits, `-`, `_` or `.`,
  starting with a letter or digit (`validate_watch_id`), so an id can never name
  a path outside `watches/`.
- A watch file carries `version: WATCH_STATE_VERSION`; a file with another
  version is refused rather than guessed at.
- `WatchState` holds `watch_id`, `targets`, `viewer_login`, `last_poll_at`,
  `last_success_at`, `last_error`, `notes` (non-error status notes),
  `next_target_index` (the rotation cursor), `rate_limit`, `targets_state` and
  the `pending` event journal.
- `targets_state` is keyed by `NurtureTarget::id()` — `issue:<repo>#<number>`,
  `pr:<repo>#<number>`, `mine_prs:<repo>`, and the filter-bearing `repo:`/`org:`
  forms with JSON-encoded list components — so a changed filter gets fresh state
  instead of a false event. Each `TargetState` carries that target's object
  ETag/URL/state, the comment, review-comment, review and timeline-event cursors
  (max id, page cursor, `since`, baseline start, pending `since` while a page is
  cut short), timeline reconciliation flags, mergeability, head SHA/author,
  merged flag, CI SHA and conclusion, the repo listing's `since` and page state,
  and the expansion cursors (`child_index`, `mine_prs` listing pages,
  open/dropping pull requests).
- **Journal and delivery contract:** a poll advances cursors and inserts new
  events into `pending` (deduped by stable event id) in the same atomic write,
  so a crash neither loses an event nor advances past one that was never
  journaled. One unread `WatchRun` report per watch at a time; a quiet tick
  produces no row and wakes nothing. `nurture_ack` drops the acknowledged ids.
  An unread or dropped report stays pending and is re-emitted by the next
  `nurture_poll`, by `nurture_arm` of the same saved spec, or by the next armed
  run after re-arming. Stopping keeps spec, cursors and journal; only explicit
  state deletion discards them.
- **One live watcher per watch:** an armed watcher holds the per-watch lock for
  its whole life; `nurture_arm` and state-mutating `nurture_poll` refuse with
  the live holder named; a stale lock is reaped by the store lock's PID check;
  `nurture_status` stays readable. `nurture_ack` coordinates through the live
  armed watcher in the same process instead of taking the lock it holds.

## Targets and event table

Target kinds (parsed in `nurture/targets.rs`): `issue`, `pr`, `mine_prs` (the
open pull requests our login authored in a repository), `repo` (new items
matching its authors/labels/state filters) and `org` (each selected repository
of an organisation, discovered through the cached repo list). Every target kind
is polled; `mine_prs` and `org` expand into children that share the poll's
request budget, rate-limit pause and round-robin rotation.

Events carry a stable id, `kind`, `repo`, `number`, `actor`, `url`, `timestamp`
and a one-line `summary` (whitespace collapsed, capped at `SUMMARY_MAX_CHARS`
characters including the ellipsis). The id is `kind:repo#number:detail`, where
the detail is the source object's id or a content-derived transition key, so
re-discovering a change dedupes in the journal instead of emitting twice.

| Event kind            | Fires on                                                           |
| --------------------- | ------------------------------------------------------------------ |
| `issue.comment`       | a new comment on the watched issue                                 |
| `issue.state`         | closed, reopened, labelled, unlabelled, assigned or unassigned     |
| `pr.comment`          | a conversation comment on the pull request                         |
| `pr.review`           | approved, changes-requested, commented or dismissed review         |
| `pr.review_comment`   | an inline review comment                                           |
| `pr.ci`               | aggregate conclusion change on the PR head (checks and statuses)   |
| `pr.mergeable`        | a known-to-known mergeability change; an unknown first read is not |
| `pr.ready_for_review` | the PR becomes ready for review                                    |
| `pr.state`            | closed, merged or reopened; a merged+closed pair is one            |
| `item.opened`         | a new issue or PR matching a `repo`/`org` listing's filters        |
| `mention`             | an `@login` mention of the viewer, boundary-matched                |
| `review_requested`    | the viewer requested as a reviewer                                 |

Events authored by the viewer's own login are ignored by default
(`is_self_authored`, case-insensitive) — including state, label and assignee
transitions whose timeline actor is our login and mergeability/CI changes driven
by a push that moved the PR head — while mergeability and CI changes on an
unchanged own-authored head (a base conflict, a CI rerun) still emit.

## Rate limits, budgets and backoff

`parse_http_response` reads the status line, headers and body of `gh api -i`
output, and `classify` turns that into a `GhVerdict`. The process exit status is
never the verdict: `gh` exits non-zero for any non-2xx response.

- **2xx** is `Ok`; **304** is `NotModified`.
- **401** and **404** are fatal, as is **403** without a rate-limit marker and
  any other **4xx**. **403** with `x-ratelimit-remaining: 0`, a `Retry-After`
  header or a "rate limit" body, and **429**, are rate-limited.
- **5xx**, any other status and a failure with no HTTP response are transient;
  without a response, output matching an authentication or permission error is
  fatal instead. A fatal verdict stops an armed watcher once with a clear
  report; a transient one keeps it armed and quiet.

`RateLimitState` (persisted per watch) records `limit`, `remaining`, `reset_at`,
`resource`, `retry_after_secs`, `paused_until` and `consecutive_failures`:

- Every response's `x-ratelimit-*` and `Retry-After` headers are stored.
  Remaining 0 with a reset still in the future pauses until that reset.
- A rate limit pauses until `Retry-After` (or the stored value, or the reset
  time, at least one second) plus jitter.
- A transient failure backs off exponentially from a five-second base, doubling
  per consecutive failure up to the five-minute cap, plus jitter (0–5 s).
- A success clears the transient backoff and its failures; a pause for an
  exhausted rate-limit window stays until its reset.
- The armed loop sleeps the configured poll interval plus jitter —
  `min(interval / 10, 5 s)` — raised to `paused_until` when a stored pause
  reaches further out.

Polling budgets: the default poll interval is 60 s
(`DEFAULT_NURTURE_POLL_INTERVAL_SECS`), a watch carries at most
`max_targets_per_watch` targets (10 by default), and one poll spends at most
`max_requests_per_poll` `gh` requests (120 by default; the config floor is
`MIN_NURTURE_MAX_REQUESTS`, the worst-case single-PR poll) across every target
and expanded child. Round-robin cursors (`next_target_index`, per-target
`child_index`) and saved page cursors mean a budget stop resumes at the stopped
target or child next poll instead of restarting from the first, and
`nurture_status` notes the target it stopped at. Org repo lists are cached under
`orgs/<org>.json` for `org_repo_cache_refresh_secs` (900 by default).

## Tool and playbook model

- Four one-verb tools with snake_case JSON arguments (no CLI flag syntax, no
  action-discriminating tool) share the `nurture` module: `nurture_arm`
  (create/update a spec and start its watcher), `nurture_poll` (one-shot poll),
  `nurture_status` (saved and armed watches, targets, cursors, pending events,
  last error, lock holder, rate-limit state) and `nurture_ack`. See
  [tools.md](tools.md#nurture-tools) for each one's behaviour.
- One built-in skill bundle, `nurture`, is embedded from
  `crates/hrdr-agent/src/templates/skills/nurture/`: `SKILL.md` (when to use,
  the arm → wake → read full context → act/reply → ack → keep listening loop,
  safety and trust rules, target selection) and six references — `issue.md`,
  `pr.md`, `repo.md`, `org.md`, `events.md` (the taxonomy and reaction matrix)
  and `respond.md` (drafting to files and posting with `gh`/`glab`).
- Built-in extraction writes the bundle to
  `$XDG_CONFIG_HOME/hrdr/skills/.builtin/` with owner-only handling, guarded by
  a `.fingerprint` marker holding the bundle-set digest and per-file digests: an
  unchanged fingerprint leaves an existing — including locally edited — copy
  alone, and ordinary skill discovery then loads it like any user skill.
- Required-tool metadata is embedded and keyed by bundle name, never read from
  the editable extracted `SKILL.md`: `nurture` requires all four `nurture_*`
  tools, and that gate is checked for listing, `skill` tool loading and prompt
  text against the agent's actual tool set. A local edit to the extracted file
  cannot remove the gate, and jailed, restricted or allow-listed profiles never
  see a `nurture` skill naming tools they lack.
- Owned-vs-external merge rules live in `references/pr.md` directly, not as a
  dependency on a user-installed skill. `respond.md` posts with
  `gh issue comment --body-file`, `gh pr review --body-file` and
  `gh pr comment --body-file`; GitLab uses the installed `glab` note commands
  (`glab mr note create <id>` — experimental in glab 1.141.0 — or
  `glab issue note <id>`, with `-m` or the body on stdin; there is no
  `--body-file`/`--message-file` flag).

## Testing the `gh` seam

- `GhRunner` models exit status, stdout and stderr, and
  `SandboxedGhRunner::with_program` runs a named program or an explicit path, so
  tests need no `PATH` mutation and no network. Most tests script responses
  in-process through `FakeGh`.
- `crates/hrdr-agent/src/nurture/tests/end_to_end.rs` drives arm → event → ack →
  re-arm through the real `SandboxedGhRunner` against a scripted `gh` program at
  an explicit path (Unix only, because the program is a `/bin/sh` script), under
  `hrdr_test_support::with_test_env`; the scripted 304 carries a non-zero exit
  status like any non-2xx, and the test asserts it is classified as not-modified
  rather than as a failure.
- Nothing in the suite needs network access or a real GitHub account, and no
  test touches the real profile.

## Open verification

- **The real 304 has not been checked against GitHub by hand yet.** Conditional
  requests (`If-None-Match` with the stored ETag) and 304 handling rely on
  `gh api -i` printing the status line and on GitHub answering 304 without
  spending the primary rate limit. Confirming that against a real `gh login` is
  still outstanding; record the result here once someone runs it.
