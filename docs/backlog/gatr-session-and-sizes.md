# gatr: say which hrdr session a job belongs to, and name job sizes

Raised 2026-12-27, after gatr 0.3.0.

**Open:** two gaps with gatr, the job queue that several sessions on one machine
share:

- **Session:** gatr lets sessions take turns. It knows Claude Code and Gemini
  CLI sessions but not hrdr's, so several hrdr sessions in one repository count
  as one and share a turn. gatr reads `GATR_SESSION`, one fixed value for the
  whole session.
- **Sizes:** the gate commands in [release.md](../release.md) name no `--size`,
  so a job over the whole workspace counts as medium where gatr's rules call for
  large.

**What it takes:** set `GATR_SESSION` to the session's id in the environment of
the commands hrdr starts, unless the user has set it (sub-agents share their
session's value); decide with the conditional `gatr` mention of
[subagent-count-limits](subagent-count-limits.md) whether to set it always or
only where gatr is installed. Add the sizes to release.md.

**Evidence:** reported by the session that maintains the shared rules; no code
under `crates/` or `apps/` sets `GATR_SESSION`.
