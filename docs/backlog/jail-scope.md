# Jail: load skills and read the git history

Raised 2026-07-30.

**Open:** `skill` is not in `JAIL_TOOLS` (`read`/`grep`/`find`/`ls`/`tree`), so
a jailed agent can only `read` a `SKILL.md` by path, and a jailed agent cannot
see the `git log` of the repository it audits.

**Decided (owner, 2026-12-26):** add `skill`, since the skill roots are already
readable, and a narrow read-only way to read the git history, not a shell.
Nothing more.

**What it takes:** `JAIL_TOOLS` and the jail's tool set, a git reader limited to
history (no hooks, pagers, external helpers or writes), tests that nothing else
becomes reachable, and `docs/sandbox.md`.

**Evidence:** `JAIL_TOOLS` (`crates/hrdr-tools/src/registry.rs`),
`SandboxMode::Jail` tool set (`construction.rs`), `docs/sandbox.md#jail` and
`#always-readable-skill-roots`.
