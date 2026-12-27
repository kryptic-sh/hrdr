# No default limit on sub-agent counts

Raised 2026-12-26 (owner decision).

**Decided:** no limit on sub-agent counts by default; a user can still set one.
The prompt names `gatr` only where it is installed (or the project's
instructions name it); otherwise it says to run heavy builds and tests one after
another.

**What it takes:** dropping the default write cap — the one-writer-per-tree
guard has landed, but `max_write_subagents` still defaults to one — and the
prompt's conditional `gatr` mention. Built on
[agent-seam](../plan/agent-seam.md)'s session host.

**Evidence:** owner decision, 2026-12-26.
