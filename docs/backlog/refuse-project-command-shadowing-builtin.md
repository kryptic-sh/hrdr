# Refuse a project command or skill that shadows a built-in

Raised 2026-12-21 (owner decision).

**Open:** in `discover_commands` / `discover_skills`, a project-root entry whose
name is a built-in's is dropped with a notice naming its path, and the built-in
stays. Today a project `.hrdr/commands/commit.md` overrides the built-in
`:commit` because project entries are discovered first.

**What it takes:** change discovery in `commands.rs`/`skills.rs` and tests;
rationale in `docs/security.md#instruction-surfaces`.
