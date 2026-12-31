# Commands and skills

Custom commands and Agent Skills: discovery and usage.

## Commands

A command is a reusable prompt template: a Markdown file whose body is sent to
the model when you type `:name [arguments]`. `$ARGUMENTS` in the body is
replaced with everything after the name (no placeholder → arguments append on
their own line), and the template's own `@file` / `@agent` mentions expand as
usual. Files are discovered from `.hrdr/commands/`, `.claude/commands/`, and
`.opencode/command/` (or `commands/`) in the project, then
`~/.config/hrdr/commands/`, `~/.claude/commands/`, and
`~/.config/opencode/command/` (or `commands/`) — first match by name wins.
Optional YAML frontmatter — `name:`, `description:` (multi-line and block
scalars both work), `args:` (a YAML list or a comma-separated string) —
candidate argument values the completion popup offers after `:name `; and
`model_invocable:` (default `true`, see below); the file's path names it
otherwise. `/commands` opens a picker over what's loaded (Enter inserts `:name `
into the input); the transcript shows the raw `:name args` you typed while the
model receives the expanded prompt.

**Command directories are walked recursively, and a nested file is namespaced by
its path.** `.hrdr/commands/git/commit.md` is `:git/commit` — the same naming
opencode uses. The canonical spelling (the listing, the picker, the completion
popup) uses `/`, but `:` and `.` are accepted as the separator too, so
`:git/commit`, `:git:commit` and `:git.commit` all reach the same file. Typing
`:git` narrows the popup to that namespace. A frontmatter `name:` overrides the
path-derived name outright and is never prefixed with its directory.

**The model can invoke a command too.** Every agent's system prompt lists the
available commands by name and one-line description (bodies excluded — the
listing is a menu), and a `command` tool loads the one it names, `$ARGUMENTS`
and all. So "review what I changed" reaches for `:review`'s checklist without
you typing it, and a sub-agent does the same — `command` is read-only, so
read-only profiles (`explorer`, `reviewer`, `planner`) keep it. A profile whose
`tools:` allow-list drops `command` loses the listing with it.

`model_invocable: false` in the frontmatter keeps a command **yours**: unlisted,
and the tool refuses it, so `:name` is the only way in.

hrdr ships built-in commands that work with zero setup:

- `:audit [low|high]` — audit the codebase for security bugs and correctness
- `:commit` — commit the working changes with a Conventional Commit message
- `:deps` — update project dependencies to their latest stable versions (generic
  runner; it learns the actual package manager with `:cli`)
- `:cli <tool>` — learn a command-line tool's real usage from the tool itself
  (`tldr`, `--help`, `man`, the repo's own scripts), so it never uses flags from
  a different version
- `:ci` — check the CI/CD pipeline status and fix any failures it finds (a no-op
  when it's passing)
- `:fix` — root-cause and fix a pasted error
- `:perf` — report performance problems: hot paths, allocations, complexity
- `:plan` — explore read-only and produce an implementation plan
- `:release [patch|minor|major]` — cut a release: bump version, update
  changelog, commit, tag, push
- `:review [low|high]` — review the pending diff for correctness bugs
- `:sweep` — run the review, audit, tidy and perf passes in one sweep
- `:test` — write tests for a change and iterate to green
- `:tickets` — create and update tickets for tasks in the context or backlog
- `:tidy` — DRY up reuse, cut dead code and over-abstraction (quality, not bugs)
- `:todo` — report what is left to work on from the session context
- `:work` — work the actionable backlog items, one slice at a time (delegate →
  review → commit); empty backlog → suggest `:sweep`

The built-in bodies live in `crates/hrdr-agent/src/templates/commands/*.md` and
are baked into the binary by `build.rs` — adding one is adding a file.

They sit last in the discovery order, so a user command file with the same name
overrides them. A project-root command with a built-in's name is refused with a
notice naming its path, and the built-in stays; a project-root skill whose
directory name is a built-in command's or built-in skill's is refused the same
way (a skill cannot shadow a built-in command — `:name` tries commands first).

In `.hrdr/commands/triage.md`:

```text
---
description: triage the open findings
---

Group the open findings by cause. Focus on: $ARGUMENTS
```

## Skills

A skill is an **Agent Skill bundle**: a directory holding a `SKILL.md` plus
whatever it references — `references/`, `scripts/`, `assets/`, anything. hrdr
reads the same bundles Claude Code, Codex and opencode do, so one directory
serves every harness; nothing here is an hrdr dialect.

Bundles are discovered from `.hrdr/skills/`, `.agents/skills/`,
`.claude/skills/` and `.codex/skills/` in the project, then
`~/.config/hrdr/skills/`, `~/.agents/skills/`, `~/.claude/skills/` and
`$CODEX_HOME/skills/` (default `~/.codex/skills/`) — first match by name wins.
Each root is walked recursively, so a grouping directory is fine
(`skills/docs/pdf-fill/SKILL.md`); the skill's name always comes from the
directory immediately containing `SKILL.md`. A project-root bundle whose
directory name is a built-in command's or built-in skill's is refused with a
notice naming it; user-scope bundles are not.

hrdr ships built-in skills as embedded bundles extracted at startup to
`~/.config/hrdr/skills/.builtin/`, which ordinary discovery then loads. The
`nurture` skill (watching GitHub issues, pull requests, repositories and
organisations for events that need attention) requires the `nurture_arm`,
`nurture_poll`, `nurture_status` and `nurture_ack` tools and is shown only to an
agent that holds them. Extraction is fingerprint-guarded and idempotent while
the binary's copy is unchanged, so local edits to the extracted copy are kept; a
bundle update leaves a locally edited file in place while updating the rest.

`SKILL.md` must open with YAML frontmatter:

- `name` (**required**) — 1–64 characters, lowercase alphanumerics with single
  hyphen separators (`^[a-z0-9]+(-[a-z0-9]+)*$`), and it must equal the
  containing directory's name
- `description` (**required**) — 1–1024 characters; this is what the model reads
  to decide whether the skill applies, so make it specific
- `license`, `compatibility`, `metadata` (optional) — recognized and preserved
- anything else is ignored, so a bundle carrying another harness's fields still
  loads

A bundle that breaks a rule is **skipped, not repaired** — `/commands` shows it
with the reason, because a skill that silently does not appear is the format's
usual complaint.

**Skills take no arguments.** There is no `$ARGUMENTS` substitution and no
`args:` frontmatter; text typed after `:name` is appended to the body as extra
context. Both invocation paths — yours and the model's — append the bundle's
base directory, so a body that says `scripts/fill.py` resolves against the
bundle rather than the working directory. A bundled script has no privilege of
its own: running one is an ordinary `shell` call under whatever the sandbox
already permits.

**The model can invoke a skill too**, exactly like a command: every agent's
system prompt lists the available skills by name and one-line description, and a
read-only `skill` tool returns the named bundle's instructions. The skill roots
stay readable in **every** sandbox mode, `jail` included — a listing whose
entries the agent is then refused permission to open would be worse than none.

Commands and skills share one `:name` namespace and one `/commands` picker, and
**a command wins a collision**: `:name` runs the command, and the shadowed skill
is marked as such in the picker (the model can still load it with the `skill`
tool).

```text
# .claude/skills/git-release/SKILL.md
---
name: git-release
description: Draft release notes and propose a version bump
license: MIT
---

## What I do

- Draft release notes from merged PRs
- Propose a version bump

Run `scripts/notes.sh` for the changelog draft.
```
