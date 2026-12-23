# Jail scope: skill and git log

Raised 2026-07-30.

**Open:** two scope calls for `jail`:

- `skill` is not in `JAIL_TOOLS` (`read`/`grep`/`find`/`ls`/`tree`), so a jailed
  agent can only `read` a `SKILL.md` by path; add `skill` so a jailed agent can
  load a listed bundle, or keep jail to the five read tools.
- `jail` loses `git log` on the audited repo; accept the cost, or add a narrow
  read-only git capability (not a general shell).

**What it takes:** two decisions, then small changes to `JAIL_TOOLS`/sandbox
docs.

**Options:** add `skill` to `JAIL_TOOLS` or keep the five read tools; add a
narrow read-only git capability or accept the lost `git log`.

**Recommendation (not an answer):** add `skill` (the skill roots are already
readable), add the narrow read-only git capability (provenance is the point of
auditing the repo).

**Evidence:** `JAIL_TOOLS` (`crates/hrdr-tools/src/registry.rs`),
`SandboxMode::Jail` tool set (`construction.rs`), `docs/sandbox.md#jail` and
`#always-readable-skill-roots`.
