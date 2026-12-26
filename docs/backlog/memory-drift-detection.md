# Memory: flag what may be out of date

Raised 2026-07-27.

**Open:** a periodic check over the memory store: check each `<slug>.md` still
has a `MEMORY.md` pointer (and vice versa) and flag stale or contradicted
memories. `rebuild_index` regenerates the index on every mutation, so files and
index cannot drift structurally; what is missing is semantic staleness and usage
tracking. Usage count is a poor proxy (a memory whose value is preventing a
mistake may never be read).

**Decided (owner, 2026-12-26):** flag only, never delete. Start with age and a
missing named file; a conflict judged by a model can come later.

**What it takes:** a pass over the store that marks such memories in what recall
shows, and tests. Usage is not tracked: a memory that prevents a mistake may
never be read.

**Evidence:** `crates/hrdr-tools/src/memory.rs`, `docs/tools.md#memory-tools`,
`docs/prompt.md#memory-placement`.
