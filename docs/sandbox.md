# Sandbox

What the sandbox confines, how each backend enforces it, and the lessons and
accepted risks that shaped it.

## The sandbox is a boundary

- **The sandbox is a boundary, not a hint** (the code is
  `crates/hrdr-tools/src/sandbox.rs` and `sandbox/`).
  - _Never confine the hrdr process itself._ No Landlock `restrict_self`, no
    prctl, outside a child `pre_exec`. hrdr does its own session/config/memory
    I/O in-process; confining it breaks the app.
  - _Never silently pretend to sandbox._ Any path that runs a command with less
    confinement than the mode asks for must set its notice first (each notice at
    most once per agent, through `SandboxNotices`). `read` degrading to
    write-confinement under Landlock is decided and allowed — being quiet about
    it is not.
  - _In `write` mode the writable set is all of it, minus any default root
    dropped because it would open hrdr's own directories (see
    [Hrdr's own directories](#hrdrs-own-directories)); in `read` mode only the
    private cache root (see
    [Read mode's private cache](#read-modes-private-cache)):_ cwd +
    `env::temp_dir()` + session scratch + tool-output + in a linked worktree the
    parent repo's whole git directory + configured extras. Drop temp and
    compilers die (so a dropped temp root points the shell's
    `TMPDIR`/`TMP`/`TEMP` at the scratch dir, with a notice); drop
    scratch/tool-output and overflow spill breaks; drop the git directory and a
    commit from a linked worktree fails. Granting all of it, not just objects
    and branch refs, was the owner's call on 2026-11-29: it is what a plain
    checkout already has, and what a user opening hrdr in their own worktree
    expects. The parent's working tree stays out.
  - _`ToolContext::new` stays unconfined._ Only `Agent::new` installs a real
    policy; hundreds of tool tests build a bare context against tempdirs.
  - _Guard model-supplied paths only._ Memory storage, overflow-spill writes and
    hook/LSP/MCP subprocesses are app infrastructure and bypass
    `resolve_read`/`resolve_write` by design. The guard's contract is _where
    writes land_, not _who typed the path_.
  - _`SECTION_SANDBOX` stays after `SECTION_ENVIRONMENT`_ (its roots name the
    per-agent cwd, so it belongs in the volatile tail), and the prompt-cache
    split anchor stays `SECTION_ENVIRONMENT`.
  - _Broad reads in `write` and `read` mode and full env passthrough to the
    confined shell (apart from the temp/cache overrides below)_ are decided
    tradeoffs, not oversights. Narrowing either is follow-up work, not a bug
    fix. Decided (owner, 2026-12-26): `env::temp_dir()` stays writable whole
    (tools expect `TMPDIR`), reads stay open with output redaction as the sole
    guard, and there is no shell-command pre-flight — the EROFS note names
    `sandbox_writable_roots`, `--sandbox-writable-root` and `!command` as the
    remedy.

## Lessons from the redesign

- **Deleting a mechanism can be the fix.** The escalation ladder existed for one
  failure — bwrap's user namespace making ssh refuse `/etc/ssh/ssh_config` — and
  removing bwrap removed the failure. Two large features (a consent gate with an
  audit trail, a widening ladder) were answering a problem the redesign deleted.
  Ask what a mechanism is _for_ before improving it.

- **A guard the front door bypasses stops only the honest path.** The `.git`
  file-tool lock refused `write`/`edit` a path `shell` reached in one step,
  while refusing legitimate `.git/info/exclude` edits and user-requested hooks.
  Same reasoning killed the network denial: it bought one hop of latency, not
  containment, because the sub-agent reports to a parent that has a network.

- **Confinement that a mode's tool set makes unreachable is not confinement.**
  `web_fetch`/`web_search`/MCP run in the hrdr parent, outside the sandbox, so a
  "confined" agent holding them had a working network egress. Jail's boundary is
  its tool set as much as its roots.

## Hrdr's own directories

The temp, cache and git default writable roots never contain hrdr's data, config
or state directory (`$XDG_DATA_HOME/hrdr`, `$XDG_CONFIG_HOME/hrdr`,
`$XDG_STATE_HOME/hrdr`), and a git or cache root never sits inside one: the
trust store, sessions, memory, `config.toml`, `auth.json` and the log live
there. When a default root would contain one (`XDG_CACHE_HOME=$HOME`, `HOME`
under the temp dir), or an existing ancestor of one — spelled or resolved — is
the same file (device and inode on Unix), the whole root is dropped: Landlock
and Seatbelt rules only add paths. The temp, scratch and tool-output roots are
dropped only when they contain one. A dropped temp root points
`TMPDIR`/`TMP`/`TEMP` at the session scratch dir, and one notice names each
dropped default root.

A linked worktree's `.git` pointer must be a direct `<common>/worktrees/<name>`
gitdir, `common` holding `HEAD`, `objects` and `refs`, with a back pointer
naming the worktree's `.git`; a `.git` symlink out of its repository is refused,
and a moved worktree's stale back pointer gets no git root and a conditional
notice naming the repository and `git worktree repair`.

The workspace and `sandbox_writable_roots` / `--sandbox-writable-root` are the
user's choice and are kept as given. A sub-agent's validated canonical folder is
passed through to the policy as it is (`AgentConfig::resolved_cwd`) instead of
being resolved a second time, and a restored run's recorded canonical folder
likewise, so a directory swapped for a link after validation cannot move a
policy root.

Paths are canonicalized before comparison: `check_write` canonicalizes the
target, Landlock opens each root per shell command and checks `/proc/self/fd`
against the policy's path (leaving a swapped root out with a notice), and
Seatbelt builds its profile from the policy's root paths per command. A symlink
inside a writable root pointing at hrdr's directories is outside a kept default
root once resolved.

In `write` mode `$XDG_CACHE_HOME/hrdr` stays writable because the package caches
grant `$XDG_CACHE_HOME` whole. It holds only the models.dev catalog
(`models.json`: model metadata), the ChatGPT account catalog
(`chatgpt_plan_models.json`: model metadata and request framing flags for the
same endpoint) and per-provider model lists (`providers/<name>.json`). Changing
them cannot send a credential or prompt to another address, weaken the sandbox
or run anything. `read` mode never grants `$XDG_CACHE_HOME` at all.

## Read mode's private cache

`read` mode (`read_only` agents, the `reviewer`/`explorer`/`planner` profiles)
refuses every workspace and host write, with **one private exception**: a
scratch root holding `npm-cache/` and `tmp/`. Without it
`npx --yes prettier@<ver> --check` failed in `reviewer` runs with
`EACCES`/`EROFS` on `~/.npm`, and reviewers fell back to stale system/editor
`prettier` versions on `PATH`.

- **Where the root lives.** Unix: `<session_scratch_dir>/read` (`0700`, with
  `npm-cache/` and `tmp/` also `0700`, reclaimed by the session scratch sweep
  once the process is gone). Windows:
  `%USERPROFILE%\AppData\LocalLow\hrdr\read-<pid>-<8 hex rand>` — under
  **LocalLow**, which Windows already labels Low integrity, so a Low-integrity
  child writes it without any `icacls` relabelling (and without granting `Write`
  roots). Medium-labelled `%TEMP%` is refused to a Low-integrity child, which is
  why Windows never uses `<session scratch>/read` there. The Windows path comes
  from `USERPROFILE` (checked absolute), not `SHGetKnownFolderPath`, so
  test-support's `USERPROFILE` redirect keeps tests inside the test sandbox; it
  is cached in a `OnceLock` per process (rebuilding the policy in `/cwd` or
  `set_cwd` keeps the same root) and sweeps stale `read-<pid>-*` siblings via
  `sweep_stale_session_dirs` once at first use.
- **What the policy carries.** When `read_scratch_root` succeeds and the root
  neither touches nor sits inside hrdr's private data/config/state directories
  (`root_touches_private` / `root_inside_private`), both `writable_roots` and
  `cache_roots` hold that one canonicalized root and `dropped_default_roots` is
  empty; `project_writable_roots()` is empty, so Landlock and Seatbelt grant it
  straight from `writable_roots` with no backend-specific code. On failure (or a
  private-dir overlap) `writable_roots` and `cache_roots` are empty, no env is
  overridden, and the prompt/denial text fall back to "nothing is writable".
  `jail` always keeps `writable_roots` and `cache_roots` empty.
- **Shell env.** In `shell_command_with_backend`, when `policy.mode == Read` and
  `cache_roots.first()` exists, `npm_config_cache` is set unconditionally to
  `<root>/npm-cache` (an inherited user path is unwritable there) and
  `TMPDIR`/`TMP`/`TEMP` to `<root>/tmp` — Landlock/Seatbelt pass the environment
  through and the Windows `__sandbox-exec` wrapper passes its own environment to
  the child, so every backend delivers the same four variables.
  `npm_config_cache` is chosen over `XDG_CACHE_HOME` so unrelated caches are not
  redirected. None of these four variables is set in `Write`, `None` or `Jail`
  (`Write` only sets `TMPDIR`/`TMP`/`TEMP` to session scratch when temp itself
  was dropped). On Windows, `npm` run from PowerShell or Git Bash reads
  `npm_config_cache`; Windows environment lookup is case-insensitive, and hrdr
  sets the variable as `npm_config_cache`, so cmd's `set` matches it too.
- **Refusals and prompt.** `check_write`, `sandbox_denial_note` and
  `sandbox_section` name the private cache/temp allowance (`$npm_config_cache`,
  `$TMPDIR`) instead of printing an empty `You may write only under: ,` list or
  claiming the machine's package caches are writable. The Windows hedged "access
  denied" note likewise says Low integrity writes only inside the private
  LocalLow cache.

## Backends

- Landlock grants full `AccessFs::from_all` (incl. `REFER`) on writable roots —
  safe only because the `/` rule lacks REFER on the source side of a cross-root
  rename; the `NotEnforced` → refuse-spawn check is the backstop. In `read` mode
  that rule covers only the private cache root above (besides `/dev/null` and
  GPU device nodes, which are always read-write). A default root dropped by the
  private-dir rule has no write rule, and a root swapped after the policy was
  built is opened, checked and left out before the ruleset is built, so the
  kernel refuses a write there. On a kernel whose Landlock ABI is below v3
  (Linux 6.2) the best-effort ruleset has no `Truncate` right: `shell` can still
  truncate files outside the writable roots. hrdr says so once per agent through
  its sandbox-notice channel and still runs the command; kernel 6.2 or newer
  covers it.

- Seatbelt profiles are author-written (`seatbelt_profile`,
  `sandbox/backend_macos.rs`). The `write` profile is validated by the kernel on
  macOS CI — `shell_write_outside_roots_is_denied_under_seatbelt` runs a real
  `sandbox-exec` and passed in run `39411371973` (checked 2026-10-20). The
  `read` profile's private cache root and `jail` (strict) profile are only
  compared as text locally (`read` gets device writes plus the canonical and
  `/private/var` ↔ `/var` literal-sibling `(subpath …)` filters for its cache
  root, nothing else). A dropped default root has no `file-write*` subpath, so
  Seatbelt's `(deny default)` refuses writes there.

- Windows `read` mode runs at Low integrity: it writes LocalLow (its private
  cache root) and refuses Medium-labelled directories such as the workspace and
  `%TEMP%`. Windows `write` mode is the exception: its shell is unconfined (see
  [Where shell runs unconfined](#where-shell-runs-unconfined)), so nothing
  OS-level keeps a write-mode shell off hrdr's own directories there; the
  in-process file tools still refuse through `check_write`.

## Jail

### What jail does

**`--sandbox jail` means jail for every agent, the write-capable main agent
included.** `effective_sandbox` returns `jail` whatever the agent's `read_only`
permission, and `Agent::new` derives every jailed gate from that one effective
mode: the fixed jail tool set (`JAIL_TOOLS`, no shell and no writers), a
read-only posture, no project instructions, commands or skills even when the
folder is trusted (a jailed session never uses a project's agent files), and no
language servers, MCP clients, ACP provider or hooks.

A jailed agent writes nothing, holds only the tools of `JAIL_TOOLS`, and reads
only its working directory, its **own isolated** scratch and tool-output
directories, and the user skill roots. Each jailed agent (sub-agents included)
gets its own private scratch/output directories, so a jailed sub-agent cannot
read its parent's saved outputs or scratch, and the system prompt names only
those per-agent roots. A jailed agent's prompt carries no memory index, turns
perform no memory recall, and no `.hrdr-mtime-probe` is written into memory
folders; the memory tools stay unavailable there. `/cwd` and `/resume` rebuild
the sandbox policy for the new folder in every mode (including `AgentHandle`'s
cached policy) and re-allow the skill roots; `grep`/`find` always take their
walk root through `resolve_read`, with or without an explicit `path`.
`SandboxPolicy::check_read` enforces this in-process on canonical paths, so it
is the same on every platform, with no OS backend.

Resuming a conversation that was held in jail, into jail, replaces the main
agent, and first stops all background work of the old one: its sub-agents, its
commands and watches, and the commands its sub-agents started. It also shuts
down the old agent's MCP servers (a connect in progress included), language
servers, ACP agent (each with what it started) and the tool bridge offered to
that agent, and kills its `session_start` and `turn_end` hooks, as an
interrupted turn kills the hook it is running; none of these starts again
(`AgentHandle::retire`). Notes about the old agent that are still queued are not
shown. None of that waits for the old agent's lock, and a tool call of it that
is still ending can add no new work
([`BackgroundGate`](../crates/hrdr-tools/src/background.rs)).

Tool-result wrapping defaults on in every sandbox mode (`none`, `write`, `read`
and `jail`); `wrap_tool_results = false` in config opts out of the registry's
and `shell`'s wrapping outside `jail` (self-wrapping tools such as `web`, MCP
tools and `session_list` still wrap their own output unconditionally), while
`jail` forces `SandboxPolicy::wrap_tool_results` on in both `Agent::new` and
`set_cwd` regardless of config. Bare `SandboxPolicy::unconfined()` — what
`ToolContext::new` installs outside `Agent` — stays unwrapped.

While jailed, a path is refused by its **form** before any filesystem call: on
Windows a UNC, device, verbatim-UNC or other verbatim prefix (except `\\?\X:\`
and `\\?\Volume{GUID}\`), a drive prefix without a root, or a colon in a later
component; on Unix an absolute path under `/net` (automounted hosts) or macOS's
`/System/Volumes/Data/net` spelling, compared without case. A prefix a readable
root itself has — a session folder on a share or under `/net` — is allowed. The
components are then walked with each symlink's target checked for form before it
is followed; on Windows the walk runs in the verbatim form (`\\?\C:\…`,
`\\?\UNC\server\share\…`), after forward slashes become backslashes and `..` is
collapsed, so a device name (`NUL`, `COM1`) or a name ending in a dot or space
is simply not found instead of naming a device or another file. The result is
canonicalized, and `check_read` and the secret guard run on that canonical path
(short names and case resolved, links followed). Callers open, list or walk the
canonical path, never the typed one, while messages show the typed path. One
guarded open in `crates/hrdr-tools` is the seam these readers use
(`open_read_file` / `open_read_dir`): `read`, `ls`, `grep`'s candidate file
reads, `@file`/`@dir` mentions, pasted paths (`text/uri-list`), `task` and
`session_message` attachments, `hrdr __peer send --attach`, and the status bar's
bounded `.git/HEAD` read. It opens a regular file only: on Unix on a
non-blocking handle (so a FIFO or device is refused on the opened handle without
hanging), on Windows refusing a device-namespace path before it is opened for
reading — typed or resolved through a link (`\\.\…`, or a `\\?\…` path whose
next component is not a drive, `UNC` or `Volume{…}`) — refusing a non-regular
handle after opening, and reopening a non-link reparse point without
`FILE_FLAG_OPEN_REPARSE_POINT` to read its content. It does not follow a link in
the last component (`O_NOFOLLOW`, or `FILE_FLAG_OPEN_REPARSE_POINT` plus the
link on the handle); after the open it applies the secret-file guard,
re-resolves the canonical path and refuses one that no longer names itself (a
swap in between reports it changed while being opened) before the swap guard
compares the opened handle's identity with the canonical path. A directory
listing goes through the open handle (on Linux via `/proc/self/fd/N`; elsewhere
the canonical path is listed and its identity compared with the handle
afterwards, discarding the listing on a mismatch — including when the listing
itself fails because the path no longer names the handle). `ls` gets no secret
check; `@dir` refuses only the whole keyring directories (`.ssh`, `.gnupg`,
`.password-store`), so an ordinary folder named `identity` or ending in
`.key`/`.pem` is listed. An oversized text mention is truncated at
`MAX_ATTACH_BYTES`, and a mention naming an existing path that cannot be
attached (refused, unreadable or not text) is reported to the user in one line
instead of being silently dropped; a missing path, a path refused by the
readable-root check that does not exist, a relative mention refused only for a
colon (`@alice:hello`), or a word that only looks like a mention stays quiet.
Every ignore-aware walker goes through the guarded `TreeWalkBuilder`
(`crates/hrdr-tools`): before `ignore` can open a `.gitignore` or `.ignore`, it
rejects a symlinked, non-regular (device, FIFO, share) or oversized (over
`IGNORE_FILE_MAX_BYTES`) one, and a root holding one. When git ignore rules are
active it also guards the markers `ignore` probes and the git exclude files it
can open: a symlinked `.git` or `.jj`, a `.git` that is neither a directory nor
a regular file under `IGNORE_FILE_MAX_BYTES`, a symlinked `.git/info`, and a
symlinked, non-regular or oversized `.git/info/exclude` (or `gitdir:`/
`commondir` chain) reject the directory or root. These checks run before
`ignore` opens the file; that open is neither no-follow nor re-checked, so a
swap in between is a residual TOCTOU window. In jail it reads no ancestor,
global or `.git/info/exclude` ignore rules; outside jail parent rules are
enabled only when every ancestor ignore file and `.git`/`.jj` marker passes the
same check, and global gitignore rules are disabled everywhere because their
discovery reads the user's and system's git config files unbounded.
`in_git_repo` counts a real regular-file or directory `.git` and never follows a
`.git` symlink. `grep` reads candidate files through `open_read_file`, and
`read` bounds the bytes streamed from an open handle by `MAX_READ_BYTES` (a
zero-length metadata stream cannot read to EOF unbounded). On Windows
`is_windows_device_path` treats `\\<host>\pipe\…`, `\\<host>\pipe.\…` and
`\\<host>\pipe \…` (a non-verbatim share trims trailing dots and spaces) and
`\\?\UNC\<host>\pipe\…` as device paths, and `canonicalize_nearest` returns a
device path without opening or canonicalizing it. Coverage:
`every_file_caller_agrees_on_the_path_table_jailed_and_not`,
`every_directory_caller_agrees_on_the_directory_table_jailed_and_not`,
`a_jailed_symlink_target_is_checked_before_it_is_followed`,
`a_swap_between_check_and_open_is_refused`,
`the_open_does_not_follow_a_link_in_its_last_component`,
`windows_device_names_in_the_folder_are_not_found_typed_or_as_a_link_target`
(Windows only),
`a_junction_in_the_folder_is_a_link_std_reports_and_the_walk_sees` (Windows
only), `reading_a_fifo_does_not_block_and_is_refused`,
`a_symlink_to_a_device_is_refused_without_reading_it`,
`dot_git_head_is_bounded_and_jailed_not_through_an_outside_link`,
`mention_paths_agree_jailed_and_not`,
`a_huge_text_mention_truncates_at_the_attach_cap`,
`git_branch_reads_head_bounded_and_not_through_an_outside_link_in_jail`,
`a_read_under_a_linked_temp_folder_opens_by_its_usual_path`,
`a_linked_skills_folder_is_readable_by_its_usual_path`,
`a_session_folder_behind_two_links_opens_by_its_usual_path`,
`listing_follows_the_open_handle_and_discards_a_mismatch`,
`read_attach_media_is_bounded_by_the_request_ceiling`,
`read_attach_file_cuts_on_a_char_boundary_and_refuses_invalid_utf8_before_the_cap`,
`attach_directory_refuses_keyring_directories_and_lists_ordinary_ones`,
`session_message_attachments_follow_the_path_table_jailed_and_not`,
`task_attachments_follow_the_path_table_jailed_and_not`,
`clipboard_file_uri_follows_the_path_table_jailed_and_not`,
`peer_cli_attachments_follow_the_path_table_jailed_and_not`,
`a_directory_with_a_symlinked_ignore_file_is_rejected`,
`a_directory_with_an_oversized_ignore_file_is_rejected`,
`a_directory_with_a_non_regular_ignore_file_is_rejected`,
`a_root_with_an_oversized_ignore_file_walks_nothing`,
`a_jail_walk_applies_gitignore_without_a_git_repository_and_an_unconfined_one_does_not`,
`a_jail_walk_ignores_git_info_exclude`,
`jail_ignores_parent_ignore_rules_and_unconfined_applies_them`,
`an_unsafe_ancestor_ignore_file_fails_the_parent_check`,
`an_unsafe_ancestor_ignore_file_is_not_read_outside_jail`,
`an_unsafe_git_marker_is_rejected_outside_jail`,
`an_unsafe_jj_marker_is_rejected_outside_jail`,
`an_unsafe_gitdir_chain_is_rejected_outside_jail`,
`an_unsafe_git_info_exclude_is_rejected_outside_jail`,
`grep_reads_files_through_the_guarded_open`,
`scan_window_bounds_a_stream_at_the_read_cap`,
`read_reads_a_zero_length_procfs_file` (Linux only), and
`windows_device_namespace_paths_are_recognised`.

### Precedence

The first rule that applies decides an agent's mode:

1. **A forced jail.** An untrusted directory, a `jail` answer to the trust
   question and a jailed conversation that `/resume` keeps jailed override every
   flag and profile.
2. **The built-in `prisoner`** stays jailed under every flag, as `--agent`,
   delegated or restored. No config entry or agent file can claim this, and a
   `[[subagent]]` entry that sets its `sandbox` gives it up.
3. **A command-line flag** (`--sandbox <mode>`, `--no-sandbox`, `--yolo`) sets
   the mode of the main agent and of every delegated, revived and restored one,
   stricter or looser.
4. **Without a flag**, `jail` from config or environment holds; otherwise the
   profile's declared `sandbox:` applies; otherwise the agent takes the
   session's mode, or its parent's when delegated.

Config `sandbox` and `$HRDR_SANDBOX` are not flags. A profile declaring `jail`
is read-only without `read_only: true`, and stays so when a flag replaces the
jail. Under rule 3 no flag gives a read-only agent write tools:

| Flag                        | Read-only agent                    | Write-capable agent |
| --------------------------- | ---------------------------------- | ------------------- |
| `--yolo`, `--sandbox none`  | `none`, so its shell is unconfined | `none`              |
| `--sandbox write` or `read` | `read`                             | `write`             |
| `--sandbox jail`            | `jail`                             | `jail`              |

A restored sub-agent run comes back in the flag's mode, or without a flag in the
mode it ran under, and then not at all if the session is more confined. It stays
read-only if it was. A `prisoner` run stays jailed, as does a jailed run whose
record does not say which profile it ran. A jailed session ignores a non-jail
flag, and neither it nor a read-only session restores a write-capable run.

### Profiles and project files

A project file never replaces or merges a same-named user-level profile
declaring `jail` (it is ignored with a notice). A broken user-level agent file
keeps the session off every project-scope agent profile only when it could not
be read whole — unreadable, not UTF-8, too large, past the cap, or an agent
directory that could not be listed to its end — or its text contains `sandbox`
in any letter case. Any other broken file is skipped with a warning, and project
profiles stay in use. A file with a bad `sandbox:` value still loads, using the
session's mode, but blocks them. A file with no frontmatter is not broken, and a
blocking file under a name an earlier user directory supplied still counts. One
notice names each blocking file and its reason and says the project's agents are
back once fixed, printed only when the project has agent files. An unreadable
directory at either scope warns and contributes no profiles; at the user level
it blocks project profiles like a file that could not be read whole. A
project-scope profile that declares `jail` is refused for `--agent`, whatever
the flag; the `agent` tool resolves profiles the same way.

A jailed session starts only jailed read-only sub-agents: a profile needing
write capability or a looser sandbox is refused, naming the cause, and so is a
restored write-capable sub-agent. Jail survives a config reload and `/new`; a
reload that changes the configured sandbox such that a restart would run a
different mode says it needs a restart, taking any launch flag, the launch's
`read_only`, the `--agent` declaration and built-in `prisoner` into account.

A jailed agent starts neither a language server nor an MCP server, refuses an
ACP provider, runs no hook and probes no shell, whatever the config says: when
the effective sandbox mode is `jail`, `Agent::new` builds no `LspRegistry` (so
`mode = "on"` pre-warms nothing and `auto` has no read-only tool that could
start one), `connect_mcp` connects nothing and returns one notice when an
enabled server is configured (a disabled entry alone prints nothing), a
delegated jailed sub-agent (`prisoner`) inherits no language servers from its
parent, and an ACP spawn is refused before it starts because the ACP provider
runs its own agent binary and tools outside hrdr's jail (the error says so and
tells you to pick another model). The reason is the sandbox's contract: LSP, MCP
and ACP subprocesses are app infrastructure that run outside the in-process
guard, and rust-analyzer executes build scripts and proc macros — so opening an
untrusted checkout jailed must not start any of them. Language servers run with
the checkout as their working directory; a stdio MCP server inherits hrdr's
process working directory and a `url` MCP server has none. The tools the model
holds spawn no subprocess, so their confinement is entirely in-process.

No `[[hooks]]` hook runs in jail — neither a lifecycle event nor a post-edit
file hook — because a hook runs outside the sandbox with the open folder as its
working directory (a hook such as `make lint` would run the untrusted
directory's Makefile). The agent registers no hooks at construction and raises
one notice when any hook is configured — for the session's agent at the start,
and a jailed sub-agent in its own transcript — so a user relying on a `pre_tool`
or `user_prompt` guard is told it is off; a configured guard does not run and
does not block. A jailed registry is also built without a shell tool and never
probes for one (`bash -c "exit 0"` would be a subprocess at construction). A
configured status-line command still runs, but starts in the user's home
directory instead of the open folder (and does not run when there is no usable
home directory: an absolute existing directory); if the open folder is the home
directory itself, it starts there too. The status-line JSON still carries the
real cwd. The editor (`$EDITOR`/`$VISUAL`) starts in the edited file's own
directory instead of hrdr's working directory, so a Ctrl+G draft opens from its
temporary file's directory. The user's own `!command` shell runs unsandboxed in
the open folder, like the status line and editor: it is the user's shell, not
the agent's. A hub-submitted `!cmd` / `:!cmd` is refused in a jailed session,
and a hub-submitted `/export` is refused when the exporting agent is jailed: the
hub may not start the user shell or write a file from outside the jail, while
the local user's own `!command` and `/export` still work. Coverage:
`a_hub_shell_escape_is_refused_in_a_jailed_session`
(`crates/hrdr-tui/src/app/e2e/jail.rs`) and
`hub_export_is_refused_in_a_jailed_session`
(`crates/hrdr-app/src/commands/dispatch.rs`). Only absolute `PATH` entries are
searched for a bare program name in every mode, so a program found only through
a relative or empty entry (`.`, `node_modules/.bin`, an empty item) is not
found; if a configured language server, MCP server or ACP agent lives there,
give its full path in the config. An editor's is given in `$EDITOR`/`$VISUAL`;
the shell has no setting. A leading `~` is expanded to the home directory first;
an unset `PATH` on Unix falls back to the fixed system directories, and on
Windows a bare name not on `PATH` falls back to the system directory and the
Windows directory (from an absolute `SystemRoot`), never the current directory.
The `PATH` a child process receives is unchanged. hrdr's own network use (the
model catalog, provider requests, the hub) is not affected by jail. Session
messaging still runs, but a jailed model has no message tools (`Agent::new`; see
[messaging.md](messaging.md)). Coverage includes
`a_jailed_agent_builds_no_language_server_and_connects_no_mcp`,
`a_prisoner_subagent_gets_no_language_server_and_keeps_the_jail_tool_set`,
`a_restored_jailed_subagent_gets_no_language_server_from_its_parent`,
`a_jailed_agent_runs_no_hook_and_a_guard_does_not_block`,
`the_same_hooks_run_at_write`,
`a_jailed_agent_notices_hooks_are_off_once_and_only_when_configured`,
`a_jailed_subagent_queues_the_hooks_notice_in_its_own_pending_notices`, the
process-level
`a_jailed_run_starts_neither_the_language_server_nor_the_mcp_server`,
`a_jailed_run_starts_no_shell_at_construction_or_on_the_first_turn`,
`a_relative_path_entry_does_not_supply_a_shell`,
`a_relative_path_entry_does_not_supply_an_acp_command`,
`a_jailed_run_runs_no_hook_and_prints_one_notice`, and the ACP refusal tests in
`crates/hrdr-agent` and `apps/hrdr/tests/headless.rs` (not an exhaustive list).

## Where shell runs unconfined

- **`shell` runs unconfined where no OS backend exists** — Windows in `write`
  mode (the Low-integrity backend confines `read` mode only), Linux without
  Landlock. The file tools stay guarded and `NO_OS_SANDBOX_NOTICE` fires, so it
  is admitted rather than silent.

- **Windows `write` mode stays unconfined, with its notice** (declined by the
  owner, 2026-12-21). Confining it with Mandatory Integrity Control, as `read`
  mode is, would mean relabelling each writable root Low
  (`icacls <root> /setintegritylevel Low`) and reverting after, because a
  Low-integrity child can write only to objects labelled Low. Declined for two
  reasons: the label persists on the user's repository if hrdr dies between
  spawn and revert, and while it is set any other Low-integrity process (a
  sandboxed browser renderer, say) can write there. Landlock and Seatbelt leave
  no trace at all.

## Output redaction

A `write`-mode shell can still read outside the workspace; the guard is on its
output, not its reads. `shell` output drops lines naming a credential file AND
redacts the hunk body of a diff touching one (`DiffRedactor`), so the
_accidental_ leak — a broad `rg`, a `git diff` of `.env` — no longer reaches the
transcript. Deliberate exfiltration is untouched and admits it.

## Always-readable skill roots

The always-readable grant (`SandboxPolicy::allow_read`) on skill roots is the
right shape even while a jailed agent holds no `skill` tool: it is what makes
adding the tool to the jail set a one-line change, and what lets a jailed agent
open a bundle a user names by path. While the cap stands, a jailed agent sees no
`skill` listing, so the "listing it cannot open" the grant was asked for cannot
arise.

## The memory tools and the sandbox

**From the 2026-08-06 security audit.** One claim was demoted from a finding to
hardening, with the trace that disproved the repro: the claim
"`SandboxMode::Read` does not confine the `memory` tool's writes" (the writers
use bare `fs::write`/`remove_file`; in `Read` mode
`SandboxPolicy::writable_roots` holds at most a private cache root no `memory_*`
path ever names, and file-tool writes go through `check_write`). Traced
unreachable in the default configuration: `effective_sandbox` floors a
write-capable session's `read` request to `Write` (test-pinned by
`effective_sandbox_matches_the_decision_table`), so `SandboxMode::Read` is only
ever entered with `read_only = true` — and the read-only tool scoping withholds
the writers (`memory_write`, `memory_edit`, `memory_delete` are write tools;
`Tool::read_only` defaults false and they never override it). Residual, recorded
as hardening below.

- **`memory_write`, `memory_edit` and `memory_delete` write outside the sandbox
  roots in every mode**, by design. The one path to them on a read-only agent —
  an explicit `tools:` allow-list naming one — is closed (2026-10-15): a
  read-only agent's allow-list can only narrow its read-only set (`Agent::new`;
  test `a_read_only_allow_list_cannot_add_a_write_tool`).

- **`memory_view` and `memory_search` are read-only, so a read-only agent holds
  them.** They read the store and change nothing in it or in the working tree
  (the mtime cache's scratch probe in the store aside, which every turn's memory
  recall already writes and removes); `Read` mode reads broadly, so reading a
  store outside the roots is what that mode allows. Jail is different: it reads
  only inside its roots, and its fixed `JAIL_TOOLS` set holds no memory tool at
  all.

- **`memory.rs` writing outside the sandbox roots is correct.** That is where
  memory lives, and routing it through `check_write` would break the feature.
  The audit framed this as a bypass to plug; it is not one. What was separable
  was _authority_, and that is handled by the read-only scoping above.

## Checked and correct as-is

Do not "fix" these: each was checked and is correct as it stands.

- `git_metadata_roots` (`sandbox/git_roots.rs`) serves hrdr **itself** being
  launched inside a user's linked worktree, where the agent must still commit.
  Its sibling `enclosing_git_dir` does the same for an agent scoped _below_ a
  repo root (a `task` with a narrow `cwd`). Both are pinned by tests; neither is
  dead code left over from the removed sub-agent worktrees.

## Accepted risks

- **Package caches are writable and shared across projects.** Content-addressed
  and integrity-checked, which is what makes it acceptable, but poisoning
  `~/.cargo/registry` affects builds the user later runs by hand. Revisit if a
  per-project cache overlay ever gets cheap. Hrdr's own cache directory stays
  under the same grant; see [Hrdr's own directories](#hrdrs-own-directories) for
  what it holds and why that is not trust or credentials.

- **`read` mode's private npm cache is writable by that session's shells.** It
  is private to the process (Unix `0700` inside per-session scratch), so no
  other user or project shares it and host `~/.npm` and the workspace stay
  read-only; `npm`/`npx` integrity-check what they fetch into `_cacache`. On
  Windows the root sits in `%USERPROFILE%\AppData\LocalLow\hrdr`, which is
  shared with any same-user Low-integrity process (for example a sandboxed
  browser renderer) — accepted rather than relabelling user directories or
  granting a Medium root that a Low-integrity child cannot write. Actual
  Low-integrity writes to a real user `LocalLow` folder are **unverified in
  automated tests** — test-support redirects `USERPROFILE` to a Medium-labelled
  temp directory — and need a manual check against a real Windows profile.
