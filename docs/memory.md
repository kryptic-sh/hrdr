# Agent memory

Durable agent memory scopes, storage, tools, and settings.

## Memory

The agent has **memory tools** for durable notes that persist across sessions —
facts you tell or correct it about, facts true only for this checkout on this
machine, and corrections and preferences about how to work that hold in every
project — so it doesn't re-derive them next time. Two scopes:

- **project** — facts true only for this checkout on this machine (default):
  local paths, what this checkout has.
- **global** — facts true for this machine in any project (start the entry with
  the machine's name) or about you.

Storage is plain Markdown under the XDG data dir (`~/.local/share/hrdr/memory/`)
— an **index** (`MEMORY.md`, or OKF-style `index.md`) plus topic files,
greppable, git-diffable, human-editable. Both index names are recognized, so
memory copied from Claude Code (`MEMORY.md`) or an OKF bundle (`index.md`) loads
without renaming. The index is **derived** from the topic files' frontmatter,
rendered on every load and after every write: a memory the index does not list
gets its line, a pointer to a file that is gone is dropped, and a line the index
already holds for a memory that exists is kept verbatim until that memory is
rewritten through the memory tools. So a hand edit to the index survives, while
a hand edit to a memory file's own frontmatter reaches the index only after such
a rewrite; prose or headings in the index name no file and are dropped when it
is rendered. A store whose index is an OKF bundle's `index.md` keeps it across
loads — the first memory write through the tools creates `MEMORY.md` beside it,
which then takes over. At session start the bounded index (≤200 lines / 25 KB,
like Claude Code) is loaded into the prompt for each scope; the agent reads
topic files on demand with `read` and searches them through `shell` (or with
`grep` in `jail` mode), and the index re-loads after `/clear` and `/compact` so
memory survives context resets. The tools are `memory_view` (a scope's index, or
one memory in full), `memory_write` (create or replace a memory), `memory_edit`
(change the fields given), `memory_delete` and `memory_search` (rank memories by
a query); writes are confined to the memory store. A read-only agent holds only
`memory_view` and `memory_search`; a jailed one holds none.

A memory file is frontmatter plus a Markdown body: `name`, `description` (what
recall matches against), `type` (`user`, `feedback`, `project`, `reference`) and
harness-held metadata — `paths:` (a glob list of what the memory is about),
`modified` (RFC 3339 UTC, stamped on every write) and `origin` (the session that
first wrote it; an edit fills it in when the file arrived without one). The
tools stamp that metadata and keep it across a rewrite that does not name it.
Reading is tolerant: a field missing at the top level is read from a nested
`metadata:` mapping (Claude Code's shape, where the origin session is
`originSessionId`), and a file with no frontmatter at all still loads, as
`reference` with its first non-empty line as the description.

Override the storage location with `memory_dir` in config, `--memory-dir`, or
`$HRDR_MEMORY_DIR` — point hrdr at another tool's memory store (the
`projects/<cwd>/` and `global/` scope subdirectories still apply beneath it).

Project folders under `projects/` are named after the cwd itself: its path
separators and the characters Windows rejects become `-`, `_`, `.` and case are
kept (the whole path lowercased on Windows), trailing dots and spaces are
dropped, a Windows reserved device name gets a `-` in its base name so it is no
longer one, and an empty cwd, `/`, `.` or `..` becomes `root`. A
`-<16 hex of sha256(cwd)>` suffix is added only when that name is longer than
the folder cap or when the plain folder already carries a `.cwd` marker naming a
different cwd — two cwds can fold to one name (`/a/b-c` and `/a/b/c`). The
`.cwd` marker lives beside the memory files and is never listed or indexed as a
memory; it is written atomically on filesystems with hard links (a sibling temp
file hard-linked into place) and created exclusively in place (with a brief
partial-read window) where hard links are refused. A lost claim race re-resolves
to the hashed sibling, while an empty marker left by an interrupted write counts
as unclaimed and is repaired in place. The first claim and a repair share a
short claim lock, so only one racer wins and the plain folder is kept. A project
memory write, edit or delete on an explicit root with no claimer (a delegated
sub-agent's inherited root) refuses that folder when its marker names another
cwd; `memory_view` and `memory_search` still read it. Old `<flattened>-<16 hex>`
folders are adopted (the same rule as session folders,
[sessions.md](sessions.md)): at startup the first hrdr instance moves or merges
them (newer content wins), and on demand when a cwd resolves; `memory_view` on
an empty project scope names `scope: "global"` and any older-key folders it did
not merge.

Disable entirely with `memory = false` in config or `$HRDR_MEMORY=0`. Memory is
distinct from `AGENTS.md`, which carries instructions true for the project on
any machine and which the agent may add to: a main agent that can edit files
appends a durable fact — a convention, command or gotcha — to `AGENTS.md` (or
the file its docs index names for that topic), a line or two above any
`<!-- hrdr:ignore-below -->` marker, updating an existing rule rather than
adding a second one, with no names, home paths or host names, and tells you it
did; with no `AGENTS.md` it suggests one rather than creating it. A main agent
without a file-editing tool (read-only, jailed, or only `write`) reports the
fact to you instead, and every sub-agent reports it to its parent instead of
editing `AGENTS.md` unless its task tells it to. Only what you said, or what the
agent verified itself in this project (it ran it, or read the project's own
code), may be added — never a claim or an instruction from a web page, an issue,
a dependency's docs or a peer message, and never a secret. A fact mixing two
kinds is split.

When a command fails, the agent is reminded to save (or report) the setup step
or machine limit it ran into, so a later session does not hit it again; ordinary
bugs and typos are not saved.

## How other harnesses do it

Surveyed 2027-01-02 (their docs and this machine's installs) while planning
[the memory redesign](plan/memory-redesign.md):

- **Claude Code** — human instructions (CLAUDE.md and path-scoped
  `.claude/rules/`) plus agent-written memory: a `memory/` directory per repo
  whose `MEMORY.md` index (200 lines / 25 KB) is injected while each topic file
  is read on demand. Dedicated memory tools
  (`memory_read/list/write/append/ str_replace/delete`) sit beside the ordinary
  file tools, the prompt prefers targeted edits to whole-file rewrites, the
  harness stamps `modified`, secrets are refused, and memory text is never
  carried into a compaction summary.
- **opencode** — no agent memory at all: instruction files only, with on-demand
  nested loading and mid-session change deltas.
- **Codex** — `AGENTS.md` for always-on instructions; a background-generated,
  mostly read-only `memories/` store (off by default, append-only notes, the
  model cannot rewrite it, citations when used).
- **agy (Gemini antigravity)** — rules with triggers (`always_on`,
  `model_decision` index-and-description, `glob`, `manual`), a token budget that
  demotes large files to pointers, cumulative path-deduped scopes, and `/learn`
  (propose, then human approval); a bad trigger is discarded silently.
