# No default limit on sub-agent counts

Raised 2026-12-26 (owner decision).

**Decided:** no limit on sub-agent counts by default; a user can still set one.
The write cap is replaced by a guard of one writer per working folder, so
several writers may run at once, each in its own copy (worktree). The prompt
names `gatr` only where it is installed (or the project's instructions name it);
otherwise it says to run heavy builds and tests one after another.

**What it takes:** dropping the default write cap for a per-folder guard and the
worktree copies for concurrent writers, the user-set cap beside it, and the
prompt's conditional `gatr` mention. Built on
[plan 28](../plan/28-agent-seam.md)'s session host.

**Evidence:** [plan 28](../plan/28-agent-seam.md) states the same decision; this
item is its home.
