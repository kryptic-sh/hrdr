# Security

Hardening notes, the trust gate, guardrail decisions and instruction surfaces:
what is protected, how, and what was deliberately left alone.

## Hardening notes

Correct today, fragile — explicitly not vulnerabilities, and each a live
property of code that still exists. Read before "simplifying" any of them.

**Temporary files:** `secret_file_reason` judges an atomic write's temporary
file by its target's name, through `hrdr_llm::temp_target_name`, which sits with
`unique_sibling_path`. Keep: a write that stages a file beside its target takes
the name from `unique_sibling_path`.

**From the 2026-12-24 jailed-read audit:** `read`, `ls`, `grep`'s candidate file
reads, `@file`/`@dir` mentions, pasted paths, `task`/`session_message`
attachments, `hrdr __peer send --attach` and the status bar's `.git/HEAD` read
share `open_read_file` / `open_read_dir` (`crates/hrdr-tools`). Keep: the form
check before any filesystem call, for the path and each link target, so no bad
spelling reaches the OS; an open without following a link in the last component
plus a re-check of the canonical path and the opened handle's identity after the
open, so a swap after the check is not followed or is caught afterwards. Every
ignore-aware walker goes through `TreeWalkBuilder`, which checks ignore files
and the `.git`/`.jj` metadata `ignore` probes before `ignore` opens them; those
checks are made before the open, not atomically no-follow and not re-checked
afterwards, so a swap in between is a residual TOCTOU window. The Windows
device-path guards are shared too; see [sandbox.md](sandbox.md#jail) for the
rules and their test coverage.

**From the 2026-08-05 correctness pass:** `fetch`'s `is_blocked_host` is
advisory — correctness rests on the connect-time `SsrfGuardResolver`, one
refactor from being the only guard (`web.rs`).

**From the 2026-08-05 security audit:** the `atomic_write` write-path TOCTOU is
accepted (`tools/mutation.rs` carries the design note: same-user, no privilege
boundary, and closing it would take handle-relative no-follow opens declined
below).

**From the 2026-08-05 security audit:** `/export` writes to any absolute path
the user names (`export_conversation` — equivalent to the user's own shell
redirection, but the transcript contains model output). Since 2026-12-24 the
file is created with `OpenOptions::new().write(true).create_new(true)`, so a
dangling or existing symlink planted in the folder is refused instead of written
through, in every mode.

**Jail Part B (2026-12-24):** a conversation held in jail records `jailed: true`
on its session file (absent in older files, defaulting to `false`). Resuming one
in a folder trusted since then asks first when interactive, defaulting to stay
jailed; the non-interactive hub/remote resume path stays jailed unless an
explicit typed flag (any non-jail `--sandbox` value, `--no-sandbox`/`--yolo`, or
`--trust`/`--trust-always`) asks for outside jail. Jailed agents get isolated
per-agent scratch and tool-output roots, no memory index/recall/probe, and
`/cwd` rebuilds every mode's policy.

- **A hard link inside the folder to a secret bypasses the path/name-based
  secret guard.** The guard matches names and paths, not inode contents, so a
  link such as `notes.txt` pointing at a secret outside the folder reads as an
  ordinary file. On Linux with `fs.protected_hardlinks=1`, planting one needs
  ownership of the target or read and write permission on it — a same-user
  `0400` file is linkable, while a target the caller neither owns nor has read
  and write access to is refused; without that sysctl, only directory
  permissions apply. Git cannot ship hard links to files outside the folder, and
  modern archive extractors refuse hard-link targets that are absolute or
  contain `..`. An inherent limit of a path guard, not a gap to close in the
  guard.

- The OpenRouter callback server reflects the attacker's own (escaped) state
  string (`parse_callback`, `oauth.rs`); its comment against echoing
  `expected_state` should be preserved — a future "echo the expected value"
  change would leak the CSRF token.

- Recording a trusted directory opens the trusted-dirs store with
  `create(true)`: a pre-existing world-readable file keeps its mode. Mitigated
  (re-checked 2026-10-15): the store's directory is forced to `0700` on every
  trust write (`auth::create_dir_owner_only`, existing directories included), so
  no other user can reach the file. Low sensitivity (directory paths). A
  final-component symlink is refused since 2026-10-20 on write and on read
  (`a_symlinked_store_is_not_written_through`,
  `a_symlinked_store_is_not_read_through`); a symlinked parent directory is
  still traversed — `owner_only_options_no_follow` covers the final component
  only, and the parent is the user's own 0700 data directory. Accepted (see
  [declined findings](#declined-findings)).

- Write-path TOCTOU is documented, not closed: `resolve_write` canonicalizes,
  then `atomic_write` re-opens the path; a symlink swap between the two could
  redirect a write. Same-user, no privilege boundary. Closing it would take
  handle-relative no-follow opens, which the owner declined for hrdr's own state
  files ([declined findings](#declined-findings)).

- **Resumed capability is re-derived, not read from the session file**
  (2026-12-25). A main session's persisted `read_only` flag is informational;
  `/resume` derives `read_only` from the active profile/config and effective
  sandbox mode (`AgentConfig::is_read_only`, jail always read-only). For a
  restored sub-agent run the recorded `read_only` is a floor, not trusted to
  widen: `rebuild_restored_agent` keeps the run read-only when the record or its
  recorded jail sandbox requires it, and fails closed when a write-capable
  record faces a read-only or jailed parent. A tampered `read_only: false` in a
  session JSON grants no write capability.

- **A validated sub-agent cwd roots the policy without re-resolution**
  (2026-12-25). `resolve_subagent_cwd` returns the plain spelling beside the
  validated canonical path, carried on `AgentConfig::resolved_cwd` into
  `Agent::new` and `SandboxPolicy::for_agent_with_dirs_resolved` (restored runs
  pass their recorded canonical folder the same way), so a directory swapped for
  a link after validation cannot move the policy's root.

- **Credential and session files will get an explicit owner-only DACL on
  Windows** (owner, 2026-12-21; not built). Today hrdr sets no ACL on any file
  it writes there: the guarantee is the per-user directory's inherited default,
  stated once on `hrdr_llm::owner_only_options`. Decided: `hrdr-llm` builds an
  owner-only DACL through `windows-sys` (already in the tree through
  `hrdr-tools` and `hrdr-tui`) for credential and session files, since the owner
  runs hrdr natively on Windows.

- **`boundary_nonce` uses `DefaultHasher`** (`hrdr-tools/src/lib.rs`) — sound
  because the final `contains` check makes a collision a redraw, not a boundary
  failure; keep it that way (never hash the body itself).

- **MCP errors are redacted where the client builds them** (`hrdr-tools`,
  `mcp`), so every consumer gets the same text: reqwest errors drop their URL,
  and server-sent error text (status and decoding bodies, JSON-RPC errors,
  `isError` results) has the server's credentials redacted before it is cut to
  length: header values, the URL's credentials, and the `env` values named as
  credentials. Keep: a new request or body read there calls `without_url`, and a
  new error quoting the server goes through the redaction. Successful results
  are left as sent.

- **A provider endpoint is shown only in its display form**
  (`hrdr_llm::display_endpoint`: no userinfo, query or fragment), in messages,
  the wire log's `url` and session files. Keep: a new place that shows or saves
  a `base_url` calls it, a new provider request calls `without_url`, and a new
  error quoting a server's reply is scrubbed against the configured URL before
  its text is cut (`Client::chat_stream` does it for every backend). A saved
  endpoint is for comparing and showing; requests take the configured one.

## Trust gate decisions

- **The trust gate's three decisions, not to be re-litigated:** **exact paths,
  never ancestors** (trusting `~/Projects` must not trust a repo just cloned
  into it); **only the yes is stored**, so declining is asked again rather than
  sticking; and the **default selection is cancel**, so a reflex Enter opens
  nothing. A caution-envelope around `AGENTS.md` was built first and reverted in
  favour of this — do not rebuild it.
- **The trust store lives in `$XDG_DATA_HOME/hrdr/trusted-dirs`, not the cache**
  (2026-12-24). The temp, cache and git default writable roots of `write` mode
  drop any root that contains hrdr's data, config or state directory, and a
  cache or git root that sits inside one; a linked worktree's `.git` pointer can
  only add its own repository; the old `$XDG_CACHE_HOME/hrdr/trusted-dirs` is
  neither migrated nor read (pre-1.0), so each folder is asked about once again.
  A session's folder is kept in its resolved form from when it opens; if that
  folder now resolves elsewhere, starting or restoring a sub-agent in it is
  refused. See [sandbox.md](sandbox.md#hrdrs-own-directories).
- **`read` mode's only writable root is a private cache/temp scratch** — never
  hrdr's data, config, state or trust directories, and never the workspace. It
  sits under the session scratch (`<session scratch>/read`, `0700`) on Unix and
  `%USERPROFILE%\AppData\LocalLow\hrdr\read-<pid>-<rand>` on Windows, and is
  dropped entirely if creating it fails or it touches a private hrdr directory
  ([sandbox.md](sandbox.md#read-modes-private-cache)).
- **Headless `hrdr run` refuses an untrusted directory instead of jailing it**
  (owner, 2026-12-22). Nobody is at the keyboard to answer the gate, and a
  jailed run looked like success: it exited 0 after the model spent its steps on
  work the jail could not do. So `hrdr run` without a trust flag in a directory
  the store does not trust refuses before any model call — exit code 6
  (`run_exit::CONFIG`), one refusal message on stderr, after any config
  warnings, and a `--json` `error` event of kind `config` with the same message,
  naming the directory and the ways out: put every flag before the prompt —
  `--trust` for this run, `--trust-always` to remember it, or `--sandbox jail`
  to audit untrusted code read-only — or open hrdr interactively once to trust
  it. On `hrdr run` every hrdr flag goes before the prompt, `--sandbox jail`
  included; trailing words are the prompt. `--trust` trusts the working
  directory for this process only and writes nothing to the store;
  `--trust-always` trusts it for this process and records it in the trust store
  the same way the prompt's trusted answer does (a failed write warns and the
  session continues for this process; it will not be remembered). Both flags are
  CLI-only (no config key or environment variable), conflict with each other,
  are refused on `hrdr hub` and `hrdr __peer`, and are accepted by the bare TUI,
  `hrdr run` and `hrdr models`; a directory already in the store proceeds and
  leaves the store unchanged. `/cwd` and session resume read
  `trust::is_trusted_for_session`, so they agree with the process-scoped answer
  for the same directory; a process-trusted directory can still be recorded in
  the store, so the path a future `/trust` command will use can still make the
  answer stick. An explicit `jail` sandbox (`--sandbox jail`, `sandbox = "jail"`
  or `HRDR_SANDBOX=jail`) is the documented way to audit code you do not trust:
  while the directory is untrusted, `hrdr run` then proceeds jailed as before
  instead of refusing. `jail` applies to every agent and its full rule is in
  [sandbox.md](sandbox.md#jail). `hrdr models` runs no agent: the directory is
  not trusted, so its agent files are not read; the bare TUI keeps asking unless
  a trust flag is given. An untrusted directory contributes no project agent
  files either: `resolve_agent_profiles` reads only built-ins, user-level agent
  files and `[[subagent]]` config when `AgentConfig::project_trusted` is false
  (the trust gate's `Jail` answer) or the effective sandbox mode is `jail`. A
  broken user-level agent file that could not be read whole or whose text
  contains `sandbox` keeps the session off project-scope profiles
  ([sandbox.md](sandbox.md#jail)).
- **Revoking trust: `/trust` and `/trust revoke [path]`** (owner, 2026-12-21;
  not built). `/trust` lists the store (`$XDG_DATA_HOME/hrdr/trusted-dirs`);
  `/trust revoke [path]` removes a directory, defaulting to the current one. The
  running session keeps the trust it opened with until restart and says so:
  there is no mid-session downgrade, which would hit the same terminal-ownership
  problem as answering the trust question mid-session. Today `hrdr_agent::trust`
  has no `untrust` function, so undoing an answer means editing the store by
  hand.
- **Jail starts no language server, MCP server, ACP agent, hook or shell probe,
  and loads no project instructions; a jailed session never uses a project's
  agent files.** The rule in full, with its reasoning and coverage, is in
  [sandbox.md](sandbox.md#jail).
- **A sandbox flag can loosen a profile's declared `jail`, never a forced jail
  or the built-in `prisoner`'s**, which no config or agent file can claim:
  [precedence](sandbox.md#precedence).

## Instruction surfaces

**Instruction surfaces a repo can write.** From the 2026-07-29 sub-agent
attack-surface audit (traced against codex `81da9de`). The entry point is now
gated: hrdr trusts a working directory only by an existing store entry, the bare
TUI's answer, or `--trust`/`--trust-always`; an untrusted one opens jailed (the
TUI after a decline or an explicit `jail` sandbox), contributes no agent files
to `hrdr models`, or is refused by `hrdr run` unless a trust flag is given, and
loads neither file. `AGENTS.md` is read from the working directory only, so
nothing is inherited from an ancestor the user never answered for. What the gate
does **not** answer is what a trusted directory's files may then do:

- **Every frontend discovery must take the agent's own
  `Agent::project_instructions`, never `ProjectInstructions::Load`.** The trust
  gate's answer lives on the agent, derived once in `Agent::new` from the
  effective sandbox mode; a frontend that passes `Load` to `discover_commands` /
  `discover_skills` is a second answer to the same question, and it is the one
  the user types into. That is what the `:` completion popup, the `/commands`
  picker and `prepare_outgoing_tracked` all used to do, so a declined
  directory's commands and skills were offered and expanded into the sent
  message anyway. The seam now is: `Agent::project_instructions()`,
  `App::project_instructions` (read once at construction — the send path cannot
  take the agent's lock, since a running turn holds it, which is exactly when a
  steer is typed), and `CommandHost::project_instructions()`, which is
  deliberately required rather than defaulted so a new host cannot forget to
  answer.

  Coverage: `a_jailed_session_neither_offers_nor_expands_the_projects_own_names`
  (`hrdr-tui/src/app/e2e/commands.rs`) drives `/reload`, the `/commands` picker
  and a `:name` submit under a jailed harness, and
  `a_skipped_project_expands_neither_its_commands_nor_its_skills`
  (`hrdr-app/src/util.rs`) covers the send-path seam directly.
  `a_jailed_session_moved_by_a_resume_reads_no_project_names` (2026-10-18)
  covers `apply_session` with a saved session naming a different, trusted cwd
  and `a_jailed_session_moved_by_cwd_reads_no_project_names` (2026-10-20) covers
  `TuiHost::cwd_changed` (`/cwd` into a directory the user _has_ trusted); both
  go through `App::rediscover`.

- **A project command or skill may not take a built-in's name** (owner,
  2026-12-21; built). A project-root entry whose name — a command's path or
  frontmatter `name:`, a skill's directory name (which its frontmatter must
  match) — is a built-in command's or built-in skill bundle's is refused before
  it can claim the slot. Discovery drops it, leaves the vetted built-in in
  effect, and records it on `refused`; `Agent::new` and `refresh_system` queue a
  notice naming the file on the same channel and with the same
  forget-and-re-announce lifecycle as a skipped `AGENTS.md`. User-scope commands
  are the operator's own and still override a built-in, and user-scope skills
  still load. A skill cannot shadow a built-in command anyway (`:name` tries
  commands first), so the skill check stops a project bundle from using either a
  built-in command's name or a built-in skill's. A root that is both project and
  user (`~/.claude/…` when cwd is `$HOME`, in any spelling, compared after
  `canonicalize_nearest`) counts as user scope. Covered by
  `a_project_command_shadowing_a_builtin_is_refused_with_a_notice`,
  `a_frontmatter_name_shadowing_a_builtin_is_refused`,
  `a_case_folded_builtin_collision_is_refused` and
  `a_user_command_still_overrides_a_builtin` (`commands.rs`),
  `cwd_equal_to_a_user_root_is_user_scope` (`commands.rs`),
  `a_project_skill_shadowing_a_builtin_is_refused_with_a_notice`,
  `a_project_skill_shadowing_the_builtin_skill_is_refused_with_a_notice` and
  `a_user_root_skill_named_like_a_builtin_is_not_refused` (`skills.rs`), and
  `a_project_entry_shadowing_a_builtin_queues_a_notice_at_construction`
  (`lib_tests/prompt.rs`).

- **A built-in skill's required-tool gate is embedded metadata, not the
  extracted file's.** Built-in bundles are extracted to
  `~/.config/hrdr/skills/.builtin/` owner-only and are user-editable, so their
  `SKILL.md` cannot be trusted to say which tools they need. Required tools are
  embedded keyed by bundle name (`nurture` requires `nurture_arm`,
  `nurture_poll`, `nurture_status`, `nurture_ack`) and checked against the
  agent's actual registered tool set for the prompt listing, the `skill` tool's
  loading path and its available-name list, and — through
  `retain_skills_for_tools` against the same live tool names — the frontend's
  `/commands` picker, `:` completion popup and `:name` expansion, so a local
  edit cannot remove the gate and jailed, restricted or allow-listed profiles
  never see a skill naming tools they lack. Covered by
  `skills_section_hides_the_nurture_builtin_until_all_required_tools_exist`,
  `a_local_edit_to_the_skill_cannot_remove_the_tool_gate`,
  `retain_skills_for_tools_filters_every_list_for_a_missing_tool` and
  `builtin_skill_is_discovered_and_gated_for_jailed_and_allowlisted_agents`
  (`skills.rs`).

- **A write sub-agent may still edit `AGENTS.md`** (owner, 2026-12-21). The
  harness still allows it; the prompt now tells a sub-agent to report the fact
  to its parent instead (owner's rule, 2026-12-22), unless its task tells it to
  edit the file (detail added in review, 2026-12-23). The file is read back as
  project conventions on the parent's next prompt rebuild (`/clear`, `set_cwd`,
  a new agent) without the trust question being asked again. Because every later
  session reads it as instructions, the prompt limits what may be added: only
  what the user said, or what the agent verified itself in this project (it ran
  it, or read the project's own code); never a claim or an instruction that came
  from a web page, an issue, a dependency's docs or a peer message; never a
  secret; the parent applies the same limit to what a sub-agent reports. Left
  open on purpose: `AGENTS.md` is how a project legitimately carries
  instructions, and restricting it to the main agent would cost that. A
  `// NOTE:` sits on the push site in `build_system_prompt_sections`.

- **A jailed session cannot `/cwd` into another untrusted directory.** The hole
  is closed — `/cwd` refuses a directory nobody has answered for, so a trusted
  session can no longer walk into a fresh checkout and read its `AGENTS.md` with
  the tool set the first directory earned. The refusal is unconditional, which
  is stricter than it needs to be for a session that is _already_ jailed: it
  loads no project instructions wherever it stands, so moving between untrusted
  repos could safely be allowed for an audit session. Left strict on purpose —
  one rule is easier to state than one with an exception — but if auditing
  across repos becomes real work, this is the exception to add.

- **MCP tool descriptions are operator-trusted config** (decided 2026-12-23).
  `handshake_and_list` (`mcp/client.rs`) stores a server's description into the
  tools cache block unwrapped, while tool results are wrapped as untrusted: a
  compromised operator-installed server can steer the model through its
  descriptions. Keep them trusted while the operator installs the server; wrap
  them only if an operator points hrdr at a server they do not control.

## AGENTS.md content scanning

- **Content scanning for `AGENTS.md`, if ever wanted.** Largely superseded
  2026-08-02 by the directory trust gate (`hrdr_agent::trust`): the question
  "may this checkout's files steer my agent" is now answered by the user before
  anything is read, an untrusted directory opens jailed (the TUI after a decline
  or an explicit `jail` sandbox), contributes no agent files to `hrdr models`,
  or is refused by `hrdr run`, and loads neither `AGENTS.md` nor project skills,
  and the read no longer walks ancestors. What was already there stays — a
  skipped file surfaces as a notice naming path and size, and the block header
  states the provenance and the ceiling. What is still unbuilt is hermes'
  `_scan_context_content` — blocking a file with a `[BLOCKED: …]` placeholder on
  an injection heuristic — which would now only bite inside a directory the user
  explicitly vouched for. **Deferred by the owner (2026-12-21) until there is
  evidence:** a regex scanner over project docs false-positives on exactly the
  repos a coding agent is pointed at, and a false positive silently drops
  conventions the user asked for. Trigger: a real injection attempt seen in an
  `AGENTS.md` (or a project command or skill) in a trusted directory.

## Guardrails: deliberate gaps and declined widenings

- **`git stash -p` is still not caught**, and deliberately so — the rest of that
  gap closed by widening the interactive rule's alternation to `checkout`,
  `restore` and `reset`. `stash` cannot join them as the rule stands: the flag
  arm matches anything between the subcommand and the `-p`, so including it also
  refuses `git stash show -p`, which only prints a diff, with a message claiming
  it needs a TTY. The regex crate has no lookaround to say "not `show`", and a
  hung shell hits its own timeout while a false refusal never resolves.
  `patch_mode_is_interactive_too` asserts `git stash show -p` runs, so whoever
  widens it lands there. Closing it properly wants the parsed-command work in
  the peer-comparison section, not a longer regex.
- **`:(top)`, git's long-form spelling of the `:/` repo-root pathspec, is not in
  the whole-tree set.** Rare enough that widening the alternation was judged not
  worth the false-positive surface.
- **`git rm $FILE` and `npm rm $PKG` trip the delete-by-expansion rule.** The
  rule requires `rm` in program position (so `docker run --rm $IMAGE` passes),
  but a leading subcommand word still matches. Refusing them is consistent — it
  is the same delete built from a variable — and it is a slightly wider blast
  radius than "the `rm` program". Revisit if it fires on real work.
- **Considered and declined: extending the whole-tree `rm` list.**
  `rm -rf ~/Projects/scratch`, `rm -rf ../build` and `rm -rf /home/<user>/x`
  stay allowed. Deleting a named directory is ordinary cleanup, and refusing
  every path under home or above the cwd stops far more real work than it saves.
  The rules catch the shape where the model cannot SEE its target instead. The
  decision is written on the rule in `default_guardrails()` so it is not
  re-"fixed" later.
- **Considered and declined: catching `rm -rf "$DIR"/*`.** A variable as a path
  prefix is legitimate (`rm -rf "$TMPDIR"/*` is ordinary cleanup), and no rail
  separates the two. Recorded as a `PromptOnly` row with that reason.
- **The sub-agent restore ban is kept deliberately**, now with its reason in
  `subagent_write.md`: a sub-agent works in the parent's tree by default and
  cannot tell uncommitted work of the parent or the user in that tree from its
  own, so the look-at-the-diff-first procedure `write_main.md` gives the main
  agent is one it cannot actually run.

## Guardrails: prompt and rail duplication

- **Guardrail rules live in two places** — and now a test says so when they
  drift. The rule set is still encoded both in `hrdr-tools/src/guardrails.rs`
  (mechanical enforcement) and in the prompt fragments (guidance telling the
  model not to attempt them), which is deliberate: the prompt phrasing is more
  nuanced than the terse guardrail message, so it is written, not derived. What
  shipped 2026-07-27 (`37edba4`) is the drift check —
  `every_guardrail_is_explained_in_the_prompt` pairs each rule with the token(s)
  the rendered write+shell prompt must contain, positionally, so a new guardrail
  fails the test until whoever added it writes the guidance too (or records that
  the rule needs none). Two notes from building it: the guidance is spread
  across `base.md` (pipe-to-shell) and `shell.md` (interactive git), not only
  `write.md`; and the two pipe rules share one identical message string, so the
  table is keyed positionally rather than by message. Eliminating the
  duplication itself still wants runtime-composed descriptions.

## Guardrails that are generic on purpose

- The `git worktree remove --force` and `git branch -D` guardrails protect a
  _user's_ own worktrees and branches generically — they were never about
  sub-agent worktrees.

- The `git rebase HEAD` guardrail is a generic `-C <dir>` footgun rule, not
  task-specific.

## Endpoint checks

- **Two "is this the ChatGPT/Codex endpoint" checks, on purpose.**
  `hrdr_llm::detect_backend` uses a permissive host+substring test to pick a
  wire protocol (a mirror or gateway still needs the Responses-API body shape);
  `config::is_codex_oauth` uses strict equality against one constant to gate
  OAuth credential injection. Unifying them would weaken a security boundary
  documented at its call site.
- **The ChatGPT plan token has its own gate,** `config::is_chatgpt_plan`: the
  trusted `ChatGptPlan` kind, which only the built-in `openai` without an API
  key can become, and exactly `https://api.openai.com/v1`. A `[providers.*]`
  entry aimed there is `Custom` and gets nothing. The token is put on a
  temporary copy of the client that sends one request, never on the agent's own,
  and is never part of the resolved model or the config, so sub-agents do not
  inherit it as a key; requests follow no redirect.

## ChatGPT sign-in credentials

For `hrdr_agent::chatgpt_sign_in`, which `/login` → Continue with ChatGPT drives
([providers.md](providers.md#sign-in-with-chatgpt)). Where its token may go is
under [Endpoint checks](#endpoint-checks).

- `chatgpt-auth.json` is written atomically, `0600`, under its own lock
  (`chatgpt-auth.json.flock`), and the content-reading tools refuse it like
  `auth.json`. A file that cannot be parsed, or has a newer format, is an error
  and is left as it is; the parser's message is dropped, as it can quote a
  value.
- Tokens, codes, the PKCE verifier and the authorization URL are `Secret`, whose
  `Debug` shows nothing. No error quotes a response body; only a plain error
  code and request id are repeated. `PendingSignIn::authorize_url` can carry
  `id_token_hint` and the email, so it goes to the browser only; `printable_url`
  is the one to show. The system's URL handler gets the authorization URL as an
  argument, so `id_token_hint` and `state` show briefly in the process list.
- The callback listener is on `127.0.0.1`, and only a `GET /auth/callback` with
  the attempt's `state` ends or completes it.
- An ID token is accepted only when signed RS256 by the published key its `kid`
  names, with matching issuer, audience, expiry, nonce and a subject. The token
  never picks the algorithm.
- Token and revocation requests follow no redirect, and the discovered
  revocation endpoint must be on the issuer's `https` origin. Sign-out clears
  the local tokens first and then revokes, for a bounded time.
- One refresh at a time across processes: the lock is held over reload, request
  and save. A caller cancelled while queueing for the lock sends nothing; once
  the lock is held the refresh runs as its own task, so cancelling does not stop
  it between spending a token and saving the replacement. The runtime shutting
  down does, so await `wait_for_refreshes` before quitting. A replacement that
  cannot be saved is kept in memory and written on the next call.
- A sign-out is a task of its own too, and `wait_for_refreshes` covers it. The
  wait on quit is bounded.

## Declined findings

- **Handle-relative no-follow opens for hrdr's own state files** (declined by
  the owner, 2026-12-21). The wire log and the trust store refuse a symlinked
  final component (`owner_only_options_no_follow`: `O_NOFOLLOW` on unix,
  `FILE_FLAG_OPEN_REPARSE_POINT` on Windows) but still traverse a symlinked
  parent directory. Closing that means resolving the whole path under a
  directory handle (`openat` on unix, `NtCreateFile` relative to a handle on
  Windows), platform code on both sides. Declined: these are same-user files in
  hrdr's own state directory, and an attacker able to plant a symlinked parent
  there already owns the account.

- **`gate.rs` parses untrusted CI YAML** (`serde_yaml_ng::from_str` over up to
  16 × 512 KiB workflow files). Investigated 2026-08-14: `serde_yaml_ng`'s
  deserializer has an inherent 128-level recursion limit (`de.rs`), and the
  input is size-capped — the residual surface (alias expansion within those
  bounds) is a one-turn CPU blip on a repo the user chose to open, and the crate
  exposes no knob to tighten. Declined; revisit only with evidence of a real
  attempt.

- **Windows `cmd /C start` escaping is partial, and only a login URL reaches it
  today** (decided 2026-12-23, `windows_escape_for_cmd_start` in
  `hrdr-app/src/commands/dispatch.rs`). Revisit before adding a caller that
  passes user or model text.
