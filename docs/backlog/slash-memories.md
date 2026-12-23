# `/memories` slash command to view saved memories

Raised 2026-12-18.

**Open:** add a local/TUI-instant slash command (register in `SLASH_COMMANDS` +
`HELP_GROUPS`, TUI `handle_slash`/`CommandHost`) showing the memories saved for
this agent/session — both the global memory scope and the per-project scope for
the current cwd. Resolve roots the same way the agent does
(`memory_dirs(cwd, memory_dir)` in `crates/hrdr-agent/src/system_prompt.rs` /
explicit `memory_roots` in `lib.rs`; global root under
`$XDG_DATA_HOME/hrdr/memory/global`, project under `projects/<cwd-slug>`;
`MEMORY.md` pointer index plus topic files). Display each scope with its path
and memories (titles/descriptions and bodies, or a readable list/detail using
the existing scrollable notice popup or picker), with empty-state and
unreadable-file handling, maybe `[global|project] [query]` arguments. Read-only,
bounded reads like `read_memory_index`, never writes memory. Tests for both
scopes, empty scopes, custom memory_dir/roots, bounded output and e2e rendering.

**What it takes:** command + UI + tests listed; not implemented.
