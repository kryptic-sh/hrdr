# Profile tool checks at load: alias other harnesses' names, refuse no-search-tool profiles

Raised 2026-08-01.

**Open:** two profile-load checks:

- Agent profile tool names: alias other harnesses', refuse the rest (owner,
  2026-12-21). A profile's `tools:` list is matched exactly against hrdr's names
  (`ToolRegistry::retain_only`), so a shared Claude Code profile
  (`tools: Read, Grep, Bash`, kept as written by `agents_dir.rs`) silently loads
  with no tools at all, and an hrdr profile naming `memory`, `cron`, `goal` or
  `agent` silently loses them after the 2026-12-21 renames. Build one documented
  alias table from Claude Code's and opencode's tool names to hrdr's (`Read` →
  `read`, `Grep` → `grep`, `Glob` → `find`, `LS` → `ls`, `Bash` → `shell`,
  `Edit`/`MultiEdit` → `edit`, `Write` → `write`, `WebFetch` → `fetch`,
  `TodoWrite` → the `todo_*` tools, `Task` → `agent_spawn`, and opencode's
  equivalents — check each against the harness's current tool list), applied to
  every profile hrdr loads, `[[subagent]]` config included. An alias maps a name
  to a set of hrdr tools, so mappings go both ways: one to many (`TodoWrite`
  grants `todo_list`, `todo_create` and `todo_update`; a harness's single
  `memory` or `cron` tool grants every `memory_*` or `cron_*` tool) and many to
  one (`Edit` and `MultiEdit` both grant `edit`), duplicates collapsing. Aliases
  decide only what is granted: the agent still calls hrdr's tools with hrdr's
  arguments; then refuse a profile naming anything still unknown, with an error
  naming the file, each unknown name and the nearest hrdr tools
  (`nearest_name`), and saying when a name has no hrdr equivalent. Keep
  consistent with `rebuild_restored_agent`'s fail-closed allow-list; add a
  CHANGELOG Breaking entry, since a profile naming an unknown tool is now
  refused.
- A profile can allow-list itself into having no search tool: `read_only` keeps
  a shell on purpose and `jail` keeps `grep`/`find`/`ls`/`tree`, but an
  `allowed_tools` list naming neither leaves an agent that can only `read` by
  exact path. Nothing validates that at load, and no prompt section can name a
  search tool it does not hold. Decided 2026-12-23: refuse such a profile at
  load with an error naming the file and the missing search tool; validation in
  profile construction (`construction.rs`), tests and a clear error.

**What it takes:** the alias table, profile validation changes and tests.
