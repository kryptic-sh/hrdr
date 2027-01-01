# Tools

How hrdr's tools are shaped and why: the interface taxonomy, tool behaviour
decisions, and tool designs already declined.

## Tool interface shape

- **A new tool picks its interface shape by rule, not by taste** (taxonomy from
  the 2026-07-27 survey of every tool). The shape is load-bearing: the
  cross-cutting layer (secret guard, LSP-on-edit, spool nudges) keys on
  JSON-schema'd fields, so a tool the harness cannot introspect is a tool it
  cannot protect.
  - _Default_ — one noun-tool, flat args object: one capability, one required
    primary arg, the rest optional flags (`read`, `edit`, `grep`). A tool with
    nothing to choose takes an empty object (`agent_usage`, the `/usage` page's
    provider cards; see [usage.md](usage.md#how-usage-is-fed-today)).
  - _`mode` enum_ — **read-only** views of one dataset (`models`:
    current/providers/models). It stays an enum because its values are filters
    on what to show, not verbs that act.
  - _Separate `prefix_subcommand` tools_ — a tool whose subcommands are verbs is
    one tool per verb, each with its own exact schema and no `op` or `action`
    selector (owner, 2026-12-21): the memory tools (`memory_view`,
    `memory_write`, …), the todo tools, the goal tools (`goal_set`, `goal_show`,
    `goal_pause`, `goal_resume`, `goal_clear`), `agent_cancel`. No alias keeps
    the old name before 1.0. One mega-schema would leave most fields meaningless
    per verb — that is the real hallucination trap. With an exact schema, an
    unknown key, including one another verb takes, is refused by the registry
    before the tool runs (`check_arg_keys`), and a missing required field by the
    tool's own argument parse before it acts, rather than by per-op checks
    inside it.
  - _CLI args-array passthrough_ — reserved for wrapping an **existing,
    well-known** CLI behind an allowlist (the removed `git` tool was the one
    case). Never the shape for a bespoke tool. A model that wants raw CLI
    already has `shell`.
  - _Time is seconds, always_ — `timeout_secs`, `interval_secs`; never `_ms` in
    a model-facing schema (`shell.timeout_ms` renamed 2026-07-27, old name
    poisoned). Removed or renamed params must be **poisoned** with an
    instructive error, and the poisoned name listed in the tool's
    `Tool::extra_arg_keys` so it reaches that error: `ToolRegistry::execute`
    refuses any other top-level key a built-in tool's schema does not declare
    (naming the nearest declared key and listing them all), so the generic
    refusal is the floor and the poison message says what replaced the old name.
    An alias a tool forgives goes in `extra_arg_keys` too, or the registry
    refuses it before serde can read it — and so does a key the tool reads but
    its schema lists only for one caller role or configuration (a sub-agent's
    `session_message` refusing `peer`, `shell`'s `shell` with one shell
    installed, `agent`'s `agent` with no profiles). MCP tools opt out
    (`Tool::checks_arg_keys`), and only top-level keys are checked: a nested
    object (`todo_create`'s items) still needs its own refusal.
  - _Shared vocabulary across tools_ — one concept keeps one field name and one
    default polarity everywhere: `pattern` + `literal: true` opt-out is the
    matching shape for both `grep` and `replace` (aligned 2026-07-27; their
    previously inverted regex defaults were a silent trap).

- **ACP tool calls use canonical tool categories at the boundary:** an ACP
  `ToolCall`/`ToolCallUpdate` `kind` maps to hrdr's tool name (`read` → `read`;
  `edit`/`delete`/`move` → `edit`; `search` → `grep`; `execute` → `shell`;
  `fetch`, `think`, `switch_mode`; `other`, blank or absent → `tool`; an unknown
  kind keeps its trimmed ASCII-lowercased spelling). `title` is a display label
  only, never the `ToolStart`/`ToolEnd` name. The first event a call is seen in
  — a `ToolCall` or a `ToolCallUpdate` that introduces it — fixes both the
  canonical name and the display args; later updates contribute output and
  status only, so `ToolStart` and `ToolEnd` agree, while an update-only call
  normalizes `kind`/`rawInput` as that first event. The args JSON is shaped for
  `tool_display` and the hub PWA: an object `rawInput` is preserved; a shell
  string becomes `command`; a non-blank read/edit string becomes `path`; any
  other non-null non-object `rawInput` (arrays, numbers, booleans, strings for
  other categories, and a blank read/edit string) is stored under `input`;
  `null` is omitted. `shell` turns a missing or blank `description` into `title`
  and keeps `command`; `read`/`edit` lift a `path` from the first location with
  a non-blank path when no path field is set, and add `title` plus formatted
  `locations` when unset; `grep` adds a `path` from the first location with a
  non-blank path only when a non-blank `pattern` is present and `path` is unset
  or blank, likewise adding `title` and formatted `locations` when unset; other
  categories preserve `rawInput` and add `title` and formatted `locations` when
  unset. `tool_display` and the PWA use `title` as the headline fallback for
  `read`/`write`/`edit`/`replace` and `grep`/`find`, treating blank path values
  as absent.

## What read_only means

- **`read_only()` means "does not mutate the working tree", not "touches no
  state".** Anything holding state only in the agent's own `ToolContext` belongs
  in the read-only set — and if its calls are order-sensitive, it opts out of
  `concurrent()` separately, which defaults to `read_only()`.

## Skill tool

`skill` loads one Agent Skill bundle by name from the agent's already-discovered
set: the prompt lists names and descriptions, and the tool returns the body plus
its base directory. A built-in skill's required-tool metadata is embedded by
bundle name (never read from the extracted user-editable `SKILL.md`) and checked
against the agent's registered tools for listing, loading, the unknown-name
available list and the frontend's `:name` surfaces (picker, completion and
expansion), so a restricted or jailed agent never sees a built-in skill whose
tools it lacks and a local edit to the extracted copy cannot remove the gate.
The tool is read-only, so a read-only profile keeps it; a profile whose `tools:`
allow-list drops `skill` loses both the tool and the listing.

## Edit and write

- **`edit` matches the live file, not a read record** (owner, 2026-12-21).
  `edit` checks no read state: `old_string` must match the live on-disk content
  exactly once, unless `replace_all` is set. Zero or multiple matches are
  refused; when nothing matches exactly, the fuzzy retry (trailing whitespace
  and typographic characters) applies only on a unique match, even with
  `replace_all`: multiple approximate matches are refused rather than replaced.
  The edit still refuses secret files and files over `read`'s size cap. A failed
  match says the text was not found and to re-read the file — there is no
  stale-file hint or command-culprit attribution, and read state is not tracked
  at all.
- **`write` creates new files only** (owner, 2026-12-21). It refuses any path
  that already exists — a file, directory or symlink — atomically: the bytes go
  to a sibling temp file and a hard link publishes them at the destination, so a
  path created in between cannot be replaced or written through. On a filesystem
  without hard links (`Unsupported`/`PermissionDenied`, and Windows
  `ERROR_NOT_SUPPORTED`/`ERROR_INVALID_FUNCTION`) it falls back to an exclusive
  create at the destination and writes the content into it: the existing-path
  refusal stays atomic, the content write itself is not. The error points at
  `edit` (or `replace` for a project-wide substitution). Parent directories are
  created as needed, and a new file is written exactly as given (no line-ending
  inference).

## Argument tolerance

- **Per-model argument tolerance.** pi repairs tool arguments per model —
  `prepareEditArguments` re-parses `edits` when it arrives as a JSON string,
  commented _"Some models (Opus 4.6, GLM-5.1) send edits as a JSON string
  instead of an array"_. hrdr's tolerance is `serde(alias)` on **path fields
  only** (`read.rs`, `edit.rs`); the payload fields that cost most when they
  fail — `old_string`/`new_string`/`content`/`pattern` — have none. The
  JSON-string case pi repairs is now handled for hrdr's one array argument that
  a string cannot also mean: the todo tools' `items` / `updates` (2026-10-15).
  `task`'s `attachments` is left refusing a string with the exact form to send,
  since a bare string there could just as well be one path.
- **Id arguments take a number or a string holding one.** Every argument that
  names a session id (`agent_cancel`/`agent_release`/`agent_peer_access` `id`,
  `todo_update`'s `id`, the todo tools' `waits_on`, a sub-agent's
  `session_message` `target`) reads `26`, `"26"`, `"#26"` and `"task#26"`
  through `hrdr_tools::parse_id`, because models copy `#26` and `task#26`
  straight out of tool output. The integer schemas stay `"type": "integer"`;
  `target` stays `"type": "string"`, and a bare number is accepted there too.
  Nothing validates arguments against the schema before `execute`, and no tool
  schema in the tree uses a type union (`["integer", "string"]`, `oneOf`,
  `anyOf`), so a first one would go to every provider untried; the tolerance
  lives in the parser, not the schema. A value that is not an id is refused with
  its JSON type and value echoed (`id_arg`).

## Shell selection

The `shell` tool (foreground and `background: true`) offers every installed
shell; `!command` uses the default shell (decided 2026-12-03). Hooks use the
default shell only (decided 2026-12-26; `hooks.rs` calls `Shell::detect()`
unconditionally).

## Shell description

`shell` takes a required `description` — a few words saying what the command
does and why, like Claude Code's Bash `description` (owner, 2026-12-21). Its
JSON schema lists it in `required` and gives an example ("Run the exit-code
tests"). It never changes what runs: a call that leaves it out (or passes a
non-string, empty, or sanitizes-to-blank value) still runs the command as
before, and the result ends with a note telling the model it is required, e.g.
``note: `description` is required on `shell` calls — add a few words saying what the command does.``
The note is appended after the command's output and caps, to both the foreground
result and the `background: true` start ack, so it is never truncated and never
counts as the command's output. The shared display model puts the sanitized
description in `ToolDisplay::headline`, which the TUI renders as the call's row
label. For a described call the raw command stays hidden behind the collapsed
activity section summary and renders below the call's description header once
the section is expanded (or under `/verbose`). Clicking a call in a section you
expanded folds it back to the summary, while under `/verbose` the section stays
open. A call without a usable description (or with an empty or whitespace-only
one) renders exactly as before. The description is sanitized with
`sanitize_display_label` (in `hrdr-transcript`, re-exported by `hrdr-tools` and
`hrdr-agent`), the display-label helper session names, peer headers and exports
also use: one line, control and invisible/bidi characters removed, bounded by
`DISPLAY_LABEL_MAX_CHARS`. The hub PWA reads the same field from `tool_start`
args itself because it does not consume the shared transcript model yet, and
shows the description as the card label with the raw args folded behind it.

## How a command reaches Git Bash

On Windows, `bash` and `sh` are MSYS programs, and a user command reaches them
in the `HRDR_SHELL_COMMAND` environment variable rather than on the command line
(decided 2026-12-21). The command line holds only
`-c 'eval ${HRDR_SHELL_SCRIPT:-exit 125}'` (`MSYS_COMMAND_ARG` in
`crates/hrdr-tools/src/tools/shell/interpreter.rs`), and `HRDR_SHELL_SCRIPT`
(`MSYS_COMMAND_SCRIPT`) copies the command into an unexported shell variable,
unsets both variables and `eval`s the copy. Every user command goes through
`Shell::invocation`: `Shell::command` for the shell tool and hooks, and the
Windows Read-sandbox wrapper, which passes the variables on by inheritance.
`Shell::runs`, the startup probe, still passes `exit 0` on the command line.

Why not argv: the MSYS runtime splits its own command line (`build_argv`,
`quoted` and `globify` in msys2-runtime's `winsup/cygwin/dcrt0.cc`). With
globbing on, its default, it reads `\\` and `\"` inside quotes as escapes, where
Rust's `Command::arg` quotes for the C runtime, so `\\` reached bash as `\`.
With `MSYS=noglob`, `quoted` honours no escape at all, so an argument holding a
`"` breaks. And, read from the source but not observed, `globify` copies each
argument through `glob`, whose pattern buffer is `MAXPATHLEN` (Cygwin's
`PATH_MAX`) long, and the copy stops at its end. Quoting by MSYS rules with
`raw_arg` fixed only the first of the three, so it was written and dropped. The
command line therefore holds no `"`, `'` or `\`, and its braces sit inside the
quotes `Command::arg` adds, which make `globify` treat them literally (read from
the source). The unquoted `$HRDR_SHELL_SCRIPT` splits on the script's single
spaces, `eval` joins the fields back with single spaces, and bash (which Git's
`sh` also is) ignores an `IFS` from the environment; POSIX lets another `sh`
honour it.

What differs from a plain `-c`: a syntax error is reported by `eval:` in place
of `-c:`; `$_` starts as `HRDR_SHELL_SCRIPT` rather than the shell's path; the
shell variable `hrdr_shell_command` is set, so `set` lists it and `set -u` does
not refuse it; a command starting with `-` is refused by `eval` as an invalid
option rather than by bash's own option parsing; and under `allexport`
(`SHELLOPTS=allexport`, or `set -a` in `BASH_ENV`) the copy is itself exported,
so children inherit the whole command. Undoing that would need a `case $- in`
pattern, a glob character the script cannot hold, or the copy kept in `$1`,
which every command would see in `$#`. `$0`, `$#`, `$LINENO` and error line
numbers are the command's own. Windows documents a cap of 32,767 characters on
one environment variable, the same as on the whole command line, so the longest
command that runs is no shorter. Not taken: bash's `export -n` (not POSIX, and
`sh` need not be bash), and an `unset` inside the `eval` of the command (a
syntax error on its first line would echo it).

## Edit matching

Deliberately NOT taken: internal space-run collapsing (indentation and
space-count differences still get the near-match message — a collapse would
break the 1:1 byte-offset recovery), and pi's duplicate-line alignment machinery
(unneeded: the span splice replaces only the matched region).

## Line endings

- **`write` and `replace` preserve an existing file's dominant line ending, as
  `edit` does** (owner, 2026-12-21). `is_crlf_dominant` in `edit.rs` is shared
  by all three tools: a CRLF-dominant file is matched and written with CRLF, so
  a `\n` in a `replace` pattern matches its CRLF ending, an explicit `\r\n`
  pattern still matches as written, a `\n` in the replacement is written as
  CRLF, and lines the replacement does not touch keep their bytes. A `write`
  built from `read` output (which strips `\r`) keeps the file's CRLF instead of
  turning every line into a diff. A new file is written exactly as given. The LF
  form is tried only when the raw text matches nothing, so in a mixed-ending
  file a pattern that matches a bare-LF line as written does not also match the
  CRLF lines.

## Memory tools

- **The no-frontmatter path stays.** A file with no `---` block at all (legacy
  Claude Code / OKF notes) is a different supported input, not malformed YAML,
  and still reads as `type: reference` with the description inferred from its
  first non-empty line. Strictness applies only to a block that claims to be
  YAML and is not.
- **The index is derived, not stored state.** `MEMORY.md` is rendered from the
  topic files at load and after every write (`render_index`), written through
  the temp-and-rename writer so a concurrent reader never sees a half file. A
  line the existing index holds for a memory is kept verbatim unless that memory
  is the one just rewritten (`regenerate`): that is how a hand edit to the index
  survives, and why a hand edit to a memory file's frontmatter reaches the index
  only after that memory is rewritten through the memory tools. Lines naming no
  existing memory (prose, headings, a dead pointer) are dropped when the index
  is rendered. A load rewrites `MEMORY.md` only when it differs, best-effort,
  never creates it over an OKF store's own `index.md`, and `memory_view` never
  writes (it is a read-only tool). A store with no memory files beside its index
  — a hand-authored one — is read as written.
- **Frontmatter metadata reads from `metadata:` too.** `type`, `modified` and
  `origin` (Claude Code's `originSessionId`) fall back to a nested `metadata:`
  mapping, so a store copied from Claude Code loads with the type and stamps it
  carries; hrdr writes them at the top level. `modified` is an RFC 3339 stamp
  the harness sets on every write, and `origin` is the writing session's id
  (`ToolContext::session_id`), set on creation and kept by later edits (an edit
  fills it in for a file that arrived without one).
- **`recall` says nothing about skipped files**, by decision — it is injected
  into every turn and is not a place to spend tokens on maintenance chatter. The
  skip is reported in the `MEMORY.md` index and `memory_search`, both of which a
  user reads deliberately.
- **`memory_write` may proceed where `memory_view`/`memory_edit` refuse.**
  Unparseable content cannot round-trip, so `backup_if_drifted` always copies it
  aside first; nothing is lost by replacing a file that has been backed up.
- **Frontmatter is handed to the parser including its opening `---`**, which
  YAML accepts as a document-start marker. That is what makes the reported
  `line L column C` count from the top of the file rather than from inside the
  block — do not "tidy" it by stripping the fence.
- **`MAX_SLUG_LEN` is 200**, chosen against the 255-byte component cap with
  headroom for the longer `<slug>.<unix_ts>-<n>.bak` names the tool derives.
- **Not covered:** exact `recall_score` ordering among several equally-matching
  memories. The search-ranking test discriminates the shared `Lowered::score`
  path; a separate ordering test was judged redundant.

## Todo tools

- **Three tools, and no call can drop an item it does not name** (owner decision
  2026-12-20). The replace-only `todo` tool lost every open item a model left
  out of one call — after a compaction it rebuilt the list from the summary and
  the replacing call wiped the rest. `todo_list` shows the list; `todo_create`
  takes a list of items, appends them and returns their ids; `todo_update` takes
  a list of changes by `id` and sets only the fields each gives. Both writers
  take lists (one item is a one-item list). There is no delete and no replace:
  an item leaves the open list by being marked `completed` (with `evidence`) or
  `cancelled`, and finished items age out (`age_completed_todos`). Every result
  echoes the whole list.
- **Any number of items may be `in_progress`** (owner decision 2027-01-01).
  Parallel slices and sub-agents leave several genuinely active at once, so
  neither writer refuses a second `in_progress` item; the status simply marks
  what is being worked on.
- **Whole or nothing.** A call refuses, changing nothing, on an unknown id, an
  item named twice, an update that changes no field, a field of the wrong JSON
  type (the refusal names the field, the type it needs and the type it got), a
  new completion without `evidence`, a link on a finished item, a self-link, a
  waiting loop (counted after finished items drop their links), a link to a live
  detached tool call (the refusal names what the id is), and a link to an id the
  session never handed out. A refusal for a new completion without `evidence`
  also carries a corrected JSON call for the first offending item.
- **`waits_on` takes any session id** (another todo, a running background
  command or watch, or a sub-agent): ids are unique across kinds, so `TodoItem`
  has one link field, and the removed `waits_on_todo` is refused with an error
  naming `waits_on`. The user's own `!command` cannot be waited on, since its
  end never reaches the model. Zero in any spelling is no link, not a gone one:
  ids start at 1, so `todo_create` ignores it and `todo_update` clears the link,
  as with `null`. A link to an id that is gone — a finished task, a todo aged
  out or cleared, a run from before a restart — is dropped with a note rather
  than refusing the call — refusals over stale links were 4 of 9 rejected `todo`
  calls in one transcript. A finished item keeps no link.
- **The turn-end nudge's deletion backstop went with the replace form.** It
  re-nudged a model whose reconciling call shrank the list; with no delete the
  shape it watched for cannot happen.
- **The turn-end TODO nudge stays quiet while background work runs** (owner
  decision 2027-01-01), the same gate the goal backstop has
  (`Agent::has_running_background_work`): a running background `shell` command,
  watch, sub-agent or detached tool call is a reason to end the turn, and the
  report wakes the agent to the list when it is delivered. Open items that wait
  on another open todo are left out of the nudge, and named separately in its
  "Waiting, not unfinished" block; an item linked to a running task never
  reaches that block, since the task's own row gates the nudge first. The
  idle-wait nudge is the exception: it is the one that still fires while
  background work runs, so a stuck command cannot leave the model idle forever
  (`idle_nudge_timeout_secs`). A session whose only background work is a
  repeating watch gets neither the turn-end nudge nor the idle one; the watch's
  own runs wake it.
- **The evidence gate checks presence, not relevance** (deferred by the owner,
  2026-12-21). A completion's `evidence` such as "git log shows 3 commits"
  satisfies a claim it does not support; whether evidence answers its claim is a
  semantic judgement a string check cannot make, and one observation is behind
  it. Trigger: a second observed completion whose evidence does not support its
  claim.
- **ACP plans reconcile against the todo list by content.** An ACP agent's
  `SessionUpdate::Plan` is a full plan snapshot by protocol, so it replaces the
  list and unmatched existing todos are dropped. Each entry matches the first
  unconsumed existing todo with the same trimmed content, preserving its `id`
  and `evidence` while updating `content` and `status` (`in_progress`,
  `completed`, `cancelled`, else `pending`); `waits_on` is preserved only while
  the matched entry remains open (`pending` or `in_progress`) and does not wait
  on itself, and cleared on `completed`/`cancelled`. Statuses are mirrored
  verbatim from the agent, so multiple `in_progress` entries in one snapshot are
  kept as reported. Duplicate entries consume distinct matches, and unmatched
  entries mint ids from the session `SessionIds` counter, sharing the session id
  space. The hrdr model never edits an ACP agent's list.

## Goal

- **One goal, no id** (owner decision 2026-12-21). A session holds at most one
  goal (`ToolContext::goal`, `Option<Goal>`), persisted as the session file's
  `goal`. It takes no id and mints nothing from the session counter. Its status
  is `pending` or `paused` (`GoalStatus`); clearing removes it, so there is no
  cancelled state.
- **Five tools, one per subcommand** (owner decision 2026-12-21; the shape rule
  is in [Tool interface shape](#tool-interface-shape)): `goal_set {content}`
  (replaces the goal; `content` required), `goal_show {}`, `goal_pause {}`,
  `goal_resume {}` and `goal_clear {reason}` (`reason` required: achieved or
  abandoned, and why; echoed in the result). Pause, resume and clear act on the
  goal there is and refuse when none is set. All five are read-only and, but for
  `goal_show`, not concurrent, as the todo tools are. The old single `goal`
  tool, its `op` names and its `id` are gone with no alias.
- **One API.** Every change to a goal goes through `Goal::apply` (a `GoalOp` in,
  a `GoalOutcome` out; `apply_goal_op` on a shared goal): the goal tools and
  `/goal <text>`, `pause`, `resume` and `clear` alike.
- **`/goal`** (owner decision 2026-12-21). Bare `/goal` shows the goal in the
  popup, or says "no goal". `/goal <text>` sets the goal at once to the text,
  normalized the same way `goal_set` normalizes it (`normalize_goal_content`:
  trimmed, control characters stripped, CRLF turned into LF), with no model
  involved (owner's final decision 2026-12-21, replacing a reword turn the model
  had to answer with `goal_set`); a user who wants it reworded asks the model,
  which calls `goal_set`. Setting a goal informs the session so it can act on it
  (owner decision 2026-12-21): the agent is told with one note, "The user set
  the goal: <text>" (`goal_set_note`), which only informs — the model decides
  what to do with it. The note takes the one path any input takes, the same busy
  or idle (`InputQueue::submit_note`): an idle agent opens a turn with it, a
  running turn takes it at its next round, or, if it ends without one, the note
  opens the next turn; either way it is delivered once. It is listed among the
  queued messages as a special pending entry (`Origin::System`). It reaches
  history as a harness note (`Origin::System`, recorded as
  `MessageOrigin::Nudge`), not as the user speaking, and a cancel before it is
  taken leaves it queued for the next turn while the goal stays set. The goal
  reminders and the turn-end nudge are unchanged. `pause`, `resume` and `clear`
  are reserved words, never goal text; there is no `set` subcommand, and
  `/goal resume` on an active goal says "goal already active".
- **Reminders.** A `pending` goal drives the turn-end nudge and the mid-turn
  reminder (`Agent::active_goal`); a paused one drives neither. Compaction
  carries the goal into the continuation (`render_carried_lists`), or says it is
  set but too long to show. Separately, `idle_nudge_timeout_secs`
  (`HRDR_IDLE_NUDGE_TIMEOUT_SECS`, default 30 minutes / `1800` seconds, `0`
  disables) drives an idle-wait nudge in the TUI and headless drivers: when the
  main agent has no turn running, background work (a running background command,
  tool call, or active sub-agent, but not a repeating watch or the user's own
  `!command`) is still running, and an unfinished TODO or active goal remains, a
  timed system note names the running `#id`s and asks the agent to check whether
  the work is stuck — leaving it running if it is still making progress, or
  cancelling with `agent_cancel` / steering with `session_message`. It re-arms
  for another full interval after each fire or change in state, never fires
  without running background work, the TUI reads the setting live on each poll
  while headless `hrdr run` reads it once at startup, applies it only while
  waiting on active background work (sub-agents, running background commands,
  detached tool calls), and does not idle-nudge delegated sub-agents directly.
  Independently of this timer, headless `hrdr run` emits a progress heartbeat
  every 30 s while waiting on active background work: `[waiting …]` on stderr by
  default, a `notice` event under `--json` (which takes precedence over
  `--quiet`), and nothing under `--quiet` without `--json`.
- **Old session files.** A file written with the earlier `goals` list loads with
  no goal: `SessionState` ignores the unknown key, so nothing is migrated.

## Rebirth

- **`rebirth` restarts the interactive session in place; the frontend owns the
  restart.** A main agent calls it with an optional `note` — the continuation
  prompt sent after restart, defaulting to `DEFAULT_REBIRTH_NOTE` ("Rebirth
  complete — continue the work from where you left off."). The tool never execs
  hrdr: it sends a `RebirthRequest` through `ToolContext::rebirth`
  (`RebirthHook`, attached to the main agent with `Agent::set_rebirth_hook`; the
  frontend also stores its handle on `AgentRegistry::set_rebirth_hook`, which is
  a stored handle the frontend copies onto the main agent rather than a second
  attachment route). A `RebirthReply::Refused` reply becomes an ordinary tool
  error; on `RebirthReply::Accepted` the frontend cancels the running turn and
  the tool future never returns a result. With no hook attached (`hrdr run`,
  `hrdr mcp`, `hrdr acp`, sub-agents, tests) the tool refuses immediately as
  defence.
- **Registered only for a capable main agent.** `AgentConfig::rebirth` is a
  frontend-supplied capability that defaults to `false`, so headless, mcp and
  acp runs never offer the tool, and `Agent::new` also requires
  `!config.delegated` so sub-agents never get it.
- **Read-only keeps it; jail does not.** `RebirthTool::read_only()` is `true`,
  so a read-only main agent keeps the tool. A jailed main agent does not,
  because `cap_to_jail_set` keeps only `JAIL_TOOLS` and `rebirth` stays outside
  that boundary, as `ask` does; a jailed TUI session therefore has no `rebirth`
  tool.
- **Preconditions refuse rather than discard.** Before replying, the frontend
  fills `RebirthPreconditions` from live state and runs
  `validate_rebirth_preconditions`: any running or retained sub-agent, active
  background command or watch, parked tool call (`park_waitouts`), queued user
  prompt (`pending_humans`) or peer message (`pending_peers`), held command
  (`queued_commands`), unsent composer draft, pending composer attachment,
  Ctrl+S stashed draft, non-empty draft on another pane, in-progress compaction,
  or missing persisted session id refuses with every blocker named.
  `queued_commands()` alone is not enough: it counts held commands, not queued
  user prompts, which cancellation would move into the composer and lose across
  the restart. A peer message accepted while admission is closing is caught by
  the post-admission re-check, refused, and kept queued on the live mailbox. A
  hub-attached session is allowed: the exiting process drops its hub client
  (closing the link) with the rest of `App`, and the relaunched session
  reconnects through the ordinary startup auto-connect (`hub.auto_connect` /
  `--remote-control`).
- **Relaunch (Unix only).** A rebirth execs hrdr in place on Unix so the same
  session resumes on the new binary; Windows refuses ("rebirth is not supported
  on Windows yet") and other non-Unix platforms refuse with their own
  no-exec-support message. Resolution, argv rebuild, the resume variable and the
  stale-binary limit are in [tui.md](tui.md#rebirth).

## Shell timeouts and lock waits

- **Time spent waiting for a lock counts against `timeout_secs`.** A foreground
  build behind a machine-wide lock was killed at the default 300 s (2026-12-21),
  and a background chain of three commands that each waited for the same lock
  was killed at 3600 s before the third had started (2026-12-26). So the timeout
  message of a foreground command suggests `background: true` with a
  `timeout_secs` that covers the wait, and the prompt asks for one background
  command per lock wait. A background command's message does not suggest it.
  Which advice a foreground timeout gives keys on `ToolContext::after_turn_end`:
  an interactive main agent (`AfterTurnEnd::Woken`) and `hrdr run`'s main agent
  (`AfterTurnEnd::WaitedFor`) are suggested `background: true`, because the
  report reaches them after the turn ends (`hrdr run` waits for it and gives its
  report a turn), while a sub-agent (`AfterTurnEnd::NotWoken`), which is not
  woken once its turn ends, is told to run it in the foreground with a larger
  `timeout_secs` instead.
- **Not chosen** (decided 2026-12-26): a longer default timeout for commands
  that start with `gatr`, and starting the timeout when the lock is taken. hrdr
  cannot see when another program takes its lock. The Environment block names
  `gatr` only where it is installed and the agent has a shell; see
  [prompt.md](prompt.md#environment-block).

## Commands end with hrdr

- **A command, hook, MCP server, language server or ACP agent hrdr starts has a
  group of its own** (a job on Windows, which a hook or an ACP agent has only
  when attaching one works), so a signal sent to hrdr's group does not reach it.
  The groups still running are listed (`end_all_process_groups` in
  `crates/hrdr-tools`), and `hrdr run` on SIGINT, SIGTERM, SIGHUP, Ctrl+C or a
  console close, and the TUI on SIGTERM and SIGHUP — on Windows its
  `Shutdown::Hangup` is the console closing — kill them all before ending as the
  signal would have ended them. A signal hrdr was started with ignored stays
  ignored.
- **The exceptions get no group of their own.** The system opener
  (`open_system_handler` in `crates/hrdr-app`) starts a browser or file manager,
  to outlive hrdr. `$EDITOR` shares hrdr's own group, because it needs the
  terminal's foreground. `codex queue`, which passes a message to a Codex
  session (`forward_to_codex_with_kind` in `crates/hrdr-agent`), has a time
  limit of its own.
- **SIGKILL cannot be handled** and is outside this.

## Background watches

- **The cron tools are gone** (removed 2026-12-26) and the repeating watch is
  the only recurring mechanism: cron's wall-clock schedules (set times on the
  clock) and its survival of a resume have no replacement here, and a periodic
  reminder needs a command such as `sleep N; echo "reminder"`.
- **A repeating watch restarts itself** (decided 2026-12-26). `shell` with
  `background: true`, `type: "watch"` and `repeat: true` starts its command
  again after every run that exits 0. Before it, a session had to start its
  mailbox listener by hand after every wake: it did so 46 times in two days,
  forgot once, and twelve messages waited unread for more than ten minutes. Not
  chosen: a nudge at the end of a turn when a watch started before is no longer
  running, since it leaves the step in the model's hands.
- **One identity and one run outcome.** A row's repeating watch is
  `BackgroundTask::repeat: Option<RepeatSpec>`: `RepeatSpec::Command(String)`
  for a `shell` watch, which keeps the command for its label and the resume
  notice, or `RepeatSpec::Watch(WatchId)` for a native watch, whose resume
  notice names the watch id and never prints a synthetic command. Every consumer
  keys on `repeat`: `stop_repeating_watches`, watch cancel, owed-report
  persistence, the resume partition, active-work checks, TODO waits,
  `Session::fork`'s active-background retain, and the TUI clear/session-switch
  paths. Each run of the watch runner (`run_background_command` in
  `tools/shell/background.rs`) ends in a `WatchRunOutcome` from `watch.rs`:
  `Report(text)` pushes a `WatchRun` row and wakes the model, `Quiet` adds no
  row and does not wake (a native tick with nothing new), and `Stop(error)` ends
  the watch with that report. `shell` maps exit 0 to `Report` and any other end
  to `Stop`; the native `nurture` watcher runs its own poll loop over the same
  seam, with its long-lived row carrying `RepeatSpec::Watch(WatchId)` and its
  reports the same `WatchRun` rows.
- **Only where a report wakes the agent.** `ToolContext::after_turn_end` is
  `AfterTurnEnd::Woken` for the main agent of a TUI session alone, and
  `repeat: true` and `nurture_arm` are refused elsewhere. Nothing touches a
  sub-agent's own rows when it is released, cancelled, expires or its parent
  clears, and a settled sub-agent is not woken by them, so its watch would run
  unread until hrdr exits. `hrdr run` takes another turn for each report, so a
  repeating watch could keep it from ending. The signal is not derived from
  `ask`, which a user can turn off.
- **One row for the watch, one per report.** The watch's `Command` row stays
  running, so its id, the panel and `agent_cancel` hold for its whole life. Each
  successful run is pushed as a finished row of its own
  (`BackgroundKind::WatchRun`), which wakes the model, is delivered once and is
  pruned at delivery, not kept for the command retention window.
- **One unread report at a time.** The next run starts only when the last run's
  report was delivered, discarded or cleared: the supervisor waits for the row
  to go (`BackgroundTask::on_removed`). During a long foreground call, a
  compaction or a blocking approval ask, events wait at their source instead of
  piling up as reports of up to 24 kB each. The minimum interval applies as
  well.
- **It never ends silently.** A non-zero exit, a timeout or a failure to start
  ends the watch, and its last report says that it is no longer listening. A
  one-shot watch's report says the same. `timeout_secs` applies to each run, so
  a quiet spell longer than it ends the watch.
- **It does not outlive its session.** `/clear`, `/new` and a session switch
  stop repeating watches first (`stop_repeating_watches`), so one session's
  events never wake another. The resume into jail that replaces the agent stops
  them with the rest of its background work (`AgentHandle::retire`), so no watch
  runs on under an older sandbox. The saved session keeps the watch through a
  clean exit too (`PersistedBackgroundTask::repeat`). The watch's next resume
  tells the model that it stopped and what it was — the command for a `shell`
  watch, the watch id for a native watch — because the history still says that
  it listens. A command longer than `REPEATING_COMMAND_MAX_CHARS` is saved
  shortened, and the notice then says not to start the cut text. A report not
  delivered by then is lost and its event was already taken, so the model is
  also told to check the source for what it missed. Known limit: a queued save
  of the session left is dropped on a `/resume`, so its watch is missing from
  that resume's notice
  ([backlog item](backlog/queued-save-dropped-on-session-switch.md)).
- **A fork is told too.** `Session::fork` keeps its source's repeating watches
  in the saved list, so the copy hears that they do not listen in it, though the
  source may still run them.
- **An idle session ticks once a second for it.** The tick is what notices a
  report, but a spinner frame every 120 ms would redraw an idle terminal for
  days, so a listening watch alone ticks every `LISTENING_TICK`. Anything else
  that needs a tick, an unread report included, keeps the spinner's rate.
- **It keeps its last `WATCH_KEPT_OUTPUTS` saved outputs** and deletes its own
  older ones, never another command's. A report with a saved output says so. The
  last ones stay when the watch ends, like any command's saved output.
- **A cancel takes the unread report too.** `cancel_background_task` marks it
  under the lock that a finishing run checks the watch and pushes its report
  under, so no report arrives after the cancel.
- **Two starts are at least `WATCH_REPEAT_MIN_INTERVAL` apart**; its doc says
  why.
- **A TODO can wait on it.** `waits_on` a repeating watch stands, and counts as
  waiting: the watch's runs each report back, and each report names the items
  waiting on its watch as still listening, so every run wakes the agent to them
  and asks it to reassess them, keeping the link while the item still waits on
  the watch.
- **What a run leaves in the background survives it.** As with any successful
  `shell` command, a child that a run started with its output redirected away
  goes on after the run. A repeating watch leaves one set per run, and
  `agent_cancel` ends only the run in progress, not those.
- **It keeps its first directory and sandbox.** Every run is built from what the
  call had, so a later directory change does not move it.
- **The retention sweep does not wait for it.** It would wait for as long as the
  watch listens. The sweep walks the sessions directory only and skips a session
  whose open-lock is held; a watch's saved outputs live in the process's
  tool-output directory, so the sweep reaches neither them nor the watch's
  working directory.
- **One guardrail approval covers every run**: the question says so, and the
  option is "Allow every run" instead of "Allow once".
- **A running watch counts as background work**, so both turn-end nudges — the
  goal and the TODO list — stay quiet for as long as a repeating watch listens.
  That is meant: a session with a goal that waits for messages is rightly idle,
  and a nudge at every turn end would push it to act without an event.
- **The idle nudge does not count it.** That nudge asks whether background work
  is stuck, and for a watch, running for hours says nothing about that. Beside
  other running work the note leaves the watch out, so it never suggests
  cancelling one (`IdleNudgeSnapshot::from_state`). Known limit: every turn
  restarts that timer, so a watch that reports more often than the interval
  keeps the nudge from coming up for stuck work beside it.

## Nurture tools

- **`nurture_arm`, `nurture_poll`, `nurture_status` and `nurture_ack`** watch
  GitHub through the user's `gh` login (`gh api -i`), spawned through the
  sandboxed shell with every argument quoted; hrdr stores and prints no token.
  Watch specs, per-target cursors/ETags and the pending event journal live under
  the user state directory
  (`$XDG_STATE_HOME/hrdr/nurture/watches/<watch-id>.json`, owner-only on Unix),
  never in config or the project checkout; the org repo-list cache lives beside
  them in `nurture/orgs/<org>.json` (owner-only, `0700` directory). `[nurture]`
  in config carries defaults only: `poll_interval_secs`,
  `max_targets_per_watch`, `max_requests_per_poll`,
  `org_repo_cache_refresh_secs` and `owned_repos`, each with an `HRDR_NURTURE_*`
  env override. `max_requests_per_poll` accepts at least 9 requests, the
  worst-case PR poll (the pull request object, the base head-commit lookup, a
  fork head's commit lookup in its head repository, timeline events, comments,
  review comments, reviews, check-runs and status), so a tight budget cannot
  starve later stages.
- **`nurture_arm` creates or updates a saved spec and arms its native watcher.**
  It makes the watch's first poll and starts one background poll loop per watch
  (not per target) as a `Command` row with `RepeatSpec::Watch(WatchId)`, driven
  like a repeating `shell` watch: the background panel shows it,
  `agent_cancel <background_task_id>` stops it, and session switch/`/clear` stop
  it through `stop_repeating_watches`. The loop polls on
  `nurture.poll_interval_secs` (default 60 s) with jitter and honours
  rate-limit/backoff pauses. Quiet ticks produce no `WatchRun` row and no wake;
  only pending unacknowledged events become a `WatchRun` report whose body is
  JSONL (one event per line) followed by the shared still-listening footline, at
  most one unread report per watch at a time. The first poll catches missing
  `gh`, auth/scope failures and invalid targets before a row exists, so a path
  that cannot arm fails clearly instead of starting a silent broken loop. Arming
  requires `AfterTurnEnd::Woken` (the main agent of an interactive session);
  headless `hrdr run`/`mcp`/`acp` stay on one-shot `nurture_poll`, and narrowing
  refuses `nurture_arm` under `no_watches` and `no_background`.
- **`nurture_poll` is a one-shot poll.** It emits one JSON object per pending
  unacknowledged event (JSONL, stable ids) and returns nothing on a quiet tick.
  While this session has the watch armed, `nurture_poll` refuses and names the
  armed background watch id, pointing at `nurture_ack` or `agent_cancel <id>`
  instead of polling by hand. Event ids enter the pending journal before a
  report is emitted and cursors advance only after that, so an unacknowledged or
  dropped report is re-emitted by the next `nurture_poll`, by `nurture_arm` of
  the same saved spec, or by the next armed run after re-arming; `nurture_ack`
  drops acked ids (including while the watch is armed in the same process).
  Stopping a watcher keeps its spec, cursor and pending journal; only explicit
  state deletion discards them. Targets are `issue`, `pr`, `repo` (issue/PR
  filters), `mine_prs` and `org`, and every kind is polled:
  - **`mine_prs`** lists the repository's open pull requests our login authored
    and polls each one exactly like a `pr` target (reviews, review comments,
    conversation comments, CI and mergeability from others) under its own child
    state beside the parent target. It never emits `item.opened` for our own
    pull requests, and the shared self-authored rules ignore activity by our own
    login. A pull request that drops out of the open listing while it was open
    gets one final poll so its close or merge is seen, then stops being polled.
    That final poll treats it as known open even when the budget never let its
    first poll run. When a poll's timeline read carries the close or merge event
    (even one the baseline skipped) the `pr.state` event reuses its actor, id
    and timestamp, so our own merge stays ignored and a later timeline report
    dedupes. Until a timeline read reports that event, the dropped pull request
    stays in the expansion and no unattributed event is invented; it leaves once
    the timeline transition has emitted.
  - **`org`** discovers the organisation's repositories from the cached repo
    list (refreshed when older than `org_repo_cache_refresh_secs`, default 900
    s), selects them by `include_repos` (an allowlist of `name` or
    `owner/name`), `exclude_repos`, `include_archived` and `include_forks`
    (sorted by name, capped at `max_repos`), and polls each selected repository
    as a `repo` listing with the default filters (every open issue and PR from
    any author `item.opened`). A repository named explicitly in `include_repos`
    is kept even when it is archived or a fork and those flags are off; an
    explicitly excluded one is always dropped. A status note names
    `include_repos` entries that match no repository of the org, or that the
    selection is empty. A refresh cut short by the request budget saves its page
    and accumulated entries in the cache file and resumes there next poll. A
    refresh that fails transiently or on a rate limit serves the last complete
    list with a status note instead of failing the watch, while an auth,
    permission or not-found failure is reported as usual.
  - **Shared budget and rotation.** All targets and every expanded child (org
    repositories, `mine_prs` pull requests) share one poll's request budget and
    rate-limit pause. A budget stop mid-way saves the stopped target's next
    child index as well as the child's own page cursor, so the next poll resumes
    at that child and then rotates through the rest instead of restarting at the
    first. A child whose primary fetch (the pull request object or the repo
    listing) GitHub answers 404 for is skipped with a status note naming it,
    leaving the other children polling; a 404 from a secondary endpoint
    (comments, reviews, check runs, timeline events) becomes a transient failure
    that backs off, and a fork head commit not resolvable in the base repository
    is looked up in the pull request's head repository, only an unresolved one
    leaving the head author unknown, so neither prunes a live child. Child state
    for repositories or pull requests no longer in the expansion is reaped after
    a completed pass that visited the whole expansion, and kept while a pass is
    stopped so an in-flight child is never dropped. A reaped child that
    reappears (a reopened pull request, a re-selected repository) starts fresh
    and its first poll re-baselines silently, so what happened while it was
    reaped is not replayed.

  Event kinds are `issue.comment`, `issue.state`, `pr.comment`, `pr.review`,
  `pr.review_comment`, `pr.ci`, `pr.mergeable`, `pr.ready_for_review`,
  `pr.state`, `item.opened`, `mention` and `review_requested`. Events authored
  by the user's own login are ignored by default — including state, label and
  assignee transitions from timeline actors and mergeability/CI changes driven
  by our own head-changing push; mergeability/CI changes on an unchanged
  own-authored head (a base conflict, a CI rerun) still emit. An unknown/null
  first `mergeable` read produces no event, only a known-to-known change does.

- **Polling resumes from stored cursors.** Timeline events start at the stored
  last page, and a paginated read cut short by the request budget saves its page
  cursor (timeline events, comments, review comments, reviews and a repo
  baseline) so the next poll resumes where it stopped instead of restarting at
  page 1. Repo listings use `since` widened by one second so a same-second later
  update is not missed; comment streams likewise widen their `since` query and
  an edited old comment still advances `comments_since` without emitting a new
  comment. A baseline walked across several polls records GitHub's `Date`
  response header from its first page (falling back to the poll clock) as its
  start, so items, comments, events or reviews created during the walk are
  emitted rather than swallowed. A 304 primary object skips timeline events only
  when no earlier events read was cut short and the object-derived state agrees
  with the event-derived state; disagreement forces an events fetch to reconcile
  a lagging timeline. A poll that stops early on its request budget notes the
  stopped target by name in `nurture_status`; that target gets first turn on the
  next poll and the others rotate fairly after it. A budget that exactly fits
  the polled targets completes cleanly with no early-stop note. GitHub's
  `merged` + `closed` pair emits one `pr.state` event. A `pr.state` whose
  timeline event the poll's events read saw (even one the baseline skipped) is
  emitted once the object shows that state, reusing the event's actor, id and
  timestamp, so a self-authored close or merge stays ignored and a later
  timeline report dedupes; this applies to any target. When a read has not seen
  the event yet, the transition waits for the timeline to report it — an
  ordinary `pr` target keeps fetching events, and a dropped `mine_prs` child
  stays in the expansion until it does.
- **One live watcher per watch.** A per-watch lock (`StoreKind::NurtureWatch`)
  prevents two sessions from polling the same spec and double-emitting: an armed
  watcher holds it for its whole life, `nurture_arm` and state-mutating
  `nurture_poll` refuse with the live holder named, a stale lock is reaped by
  its PID check, and `nurture_status` stays readable (showing only a live lock
  holder, not a dead PID). `nurture_ack` coordinates with a live armed watcher
  in the same process instead of taking the file lock it holds. Transient
  failures back off with jitter and stay quiet; authentication or scope errors
  stop the armed watcher once with a clear report. A same-process re-arm or poll
  waits briefly for a stopped watcher to release its lock before reporting that
  it is still stopping, and cancelling a native watch keeps its saved spec,
  cursors and pending events and says so (the shell-flavoured working-directory
  note applies only to shell commands). `nurture_poll`, `nurture_status` and
  `nurture_ack` remain available under `narrowing.no_watches`; `nurture_arm` is
  refused by it and by `no_background`.

## Lessons

- **`gate_rank` and `kind_rank` stay apart** (decided 2026-12-23). `gate_rank`
  (`gate.rs`) and `kind_rank` (`verification.rs`) share the same Format…Test
  mapping but answer different questions, as `gate_rank`'s doc comment says;
  merge them only if the duplication is wanted on principle.

- **Removing a tool means auditing what it was the only home for.** `grep`
  filtered credential files out of its own output; deleting it from every
  non-jail mode would have left `shell` — the actual search path — with no
  secret handling at all.

- **"Available and ignored" is the only usage figure worth acting on.** That a
  tool the model was handed gets called measures availability, not need.

## Declined tool designs

- **Batched `edits[]` on the `edit` tool — declined 2026-07-26.** The design was
  worked through (flat `edits: [{path, old_string, new_string}]`, anchors
  resolved against as-read content, two-phase all-or-nothing) and rejected on
  cost/benefit: single edits are what models handle best; with prompt caching
  the marginal cost of a second edit call is its own args plus the trimmed
  result, so the batch's real saving is round-trip latency — not worth the
  validation/overlap/error-reporting machinery, which is its own bug surface.
  The failure-retry cost that motivated it is handled at the root instead by the
  unique-match rule against the live file and the fuzzy retry. Two constraints
  on any revival: tool args must be object-rooted, so a bare array can never be
  the schema; and pi's version is worth reading first (matching against the
  **original** content, overlaps rejected naming both indices, applied in
  reverse) because hrdr would feel it more — every mutating call is a
  serialization barrier, and hrdr serializes **all** mutation globally where pi
  queues per realpath.

- **A CLI-shaped tool surface — rejected 2026-07-27.** Asked whether every tool
  should be an args-array like `git`. No: model CLI fluency is with _existing_
  CLIs (available through `shell`), an invented CLI grammar is less familiar
  than JSON function-calling, args-arrays give zero field-level schema guidance,
  and the whole cross-cutting layer (secret guard, LSP-on-edit, spool nudges)
  keys on knowing which field is the path. `git`'s shape is right **because it
  wraps a known CLI behind an allowlist**, not because args-arrays are good.

- **Merging the three LSP tools into one `lsp` tool with an operation enum.**
  Opencode collapsed nine operations into one tool and had to make
  `line`/`character` **required** even for `workspaceSymbol`, which ignores
  them. The enum only pays past ~6 operations. **Add ops as new tools if
  wanted.**

- **Moving hrdr's tool descriptions into `.txt` files.** Opencode does, but it
  composes at runtime on top of them — `include_str!` would be a lateral move.
  The change that matters is the return type (`&'static str` → `String`),
  recorded in [peer-comparison.md](peer-comparison.md#ideas-gated-on-a-trigger).

- **`tree.rs` and `replace.rs` do not go through `ignore_walker`.** Both call
  the shared guarded `TreeWalkBuilder` directly with their own options —
  `tree.rs` sets a variable `max_depth` and its `hidden` flag, `replace.rs`
  walks `hidden(false)` and honours in-tree `.gitignore`/`.ignore` under the
  shared policy ([sandbox.md](sandbox.md#jail)) — so they stay off the shared
  `ignore_walker` that `find` and `grep` use.
