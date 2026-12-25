# Headless `hrdr run --agent reviewer` ergonomics: progress, step cap, and jail git inspection

2026-12-25.

**What is open.** Orchestrating `hrdr run --agent reviewer` headlessly from
another agent surfaced three small friction points:

1. **`--quiet` hides all liveness signal during multi-minute reviews.** Without
   `--quiet`, `hrdr run` streams compact tool/usage lines to stderr so a parent
   orchestrator can see progress; with `--quiet`, stderr stays completely silent
   until the final reply, making an active 4-minute review indistinguishable
   from a hung request.
2. **Unbounded review depth without `--max-steps`.** On larger diffs,
   `--agent reviewer` can spend 30–40+ tool rounds (10–15 minutes) reading
   tangential files unless the caller passes `--max-steps N` explicitly.
3. **Ephemeral worktrees under `--sandbox jail` cannot inspect git state.**
   Running `hrdr run --sandbox jail --agent reviewer` in an untrusted git
   worktree disables shell access completely, so the reviewer cannot run
   `git status` or `git diff` and has to fall back to reading files blindly (see
   also `jail-scope.md`).

**What it would take.**

- Add a lightweight progress/heartbeat mode (or let `--quiet` keep a single
  periodic/step-count stderr line, or add `--progress`) for headless callers.
- Consider a sensible default `--max-steps` budget (or profile setting) for the
  built-in `reviewer` agent so unattended reviews wrap up predictably.
- Coordinate with `jail-scope.md` on a narrow read-only `git status` /
  `git diff` capability (or `--sandbox read` in untrusted worktrees) for
  read-only review agents.
