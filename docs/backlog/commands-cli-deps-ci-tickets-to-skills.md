# Move `cli`, `deps`, `ci` and `tickets` to skill bundles

Raised 2026-12-21 (owner decision).

**Open:** turn the four built-in commands into skill bundles: a thin `SKILL.md`
router plus one `references/` file per ecosystem; `cli` first drops its
`args: [tool]`; `tickets`' search-then-comment dedup may want a script rather
than prose. Their entries in `COMMAND_FILES` go, and the CHANGELOG names the
move.

**What it takes:** bundle files and tests; the shared embedding/extraction
mechanism already exists (built-in skill bundles under
`crates/hrdr-agent/src/templates/skills/`, extracted to
`~/.config/hrdr/skills/.builtin/` with a fingerprint marker and required-tool
metadata). Rationale in `docs/commands.md#which-built-ins-could-become-skills`.
