# Memory drift detection

Raised 2026-07-27.

**Open:** a periodic prune/verify pass over the memory store: check each
`<slug>.md` still has a `MEMORY.md` pointer (and vice versa) and flag/prune
stale or contradicted memories. `rebuild_index` regenerates the index on every
mutation, so files and index cannot drift structurally; what is missing is
semantic staleness and usage tracking. Usage count is a poor proxy (a memory
whose value is preventing a mistake may never be read).

**What it takes:** an owner call on what counts as stale/contradicted and
whether to prune or flag; then a pass and tests.

**Options:** prune or only flag; treat age, a missing named file, or a
model-judged conflict as stale; track usage or not.

**Recommendation (not an answer):** flag only, using age and a missing named
file first, and add model-judged conflicts later — `rebuild_index` already keeps
the structural index consistent on every mutation.

**Evidence:** `crates/hrdr-tools/src/memory.rs`, `docs/tools.md#memory-tools`,
`docs/prompt.md#memory-placement`.
