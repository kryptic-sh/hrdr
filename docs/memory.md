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
without renaming. At session start the bounded index (≤200 lines / 25 KB, like
Claude Code) is loaded into the prompt for each scope; the agent reads topic
files on demand with `read` and searches them through `shell` (or with `grep` in
`jail` mode), and the index re-loads after `/clear` and `/compact` so memory
survives context resets. The tools are `memory_view` (a scope's index, or one
memory in full), `memory_write` (create or replace a memory), `memory_edit`
(change the fields given), `memory_delete` and `memory_search` (rank memories by
a query); writes are confined to the memory store. A read-only agent holds only
`memory_view` and `memory_search`; a jailed one holds none.

Override the storage location with `memory_dir` in config, `--memory-dir`, or
`$HRDR_MEMORY_DIR` — point hrdr at another tool's memory store (the
`projects/<cwd>/` and `global/` scope subdirectories still apply beneath it).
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
