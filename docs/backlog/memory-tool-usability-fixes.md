# Memory tool: a silent type loss, no duplicate warning, and a scope miss that points nowhere

2027-01-02. From reading the recent hrdr, crcbl and infr session logs (four
active sessions, 151 memory-tool calls) — see
[pre-compaction-memory-nudge-missed](pre-compaction-memory-nudge-missed.md) for
the nudge race that lost one of those saves.

## What the sessions showed

- **`memory_write` flattens `type` on a rewrite.**
  `crates/hrdr-tools/src/memory.rs` builds the memory with
  `input_type(...)?.unwrap_or(MemType::Reference)`, so a type-less overwrite of
  an existing memory resets its type to `reference` (6 type-less writes in one
  session; `hrdr-v0-40-release-in-progress` went `project` → `reference` this
  way). `memory_edit` keeps the stored type when omitted. The result text also
  says "saved", not whether it created or replaced.
- **Near-duplicates are written without a word.** Five parallel sub-agents each
  wrote the same gatr perf-lock fact into global memory (five files, ~5.9 KB);
  one session wrote the same standing order into global and project scope three
  minutes apart. Nothing on write compares against the store, and the injected
  `templates/memory.md` tells the model to "update the existing memory rather
  than duplicating it" while naming only `memory_write`.
- **A wrong-scope read dead-ends.** With `scope` omitted the store is the
  project one; the miss error is `no {scope} memory named '{slug}' ({e})` and
  does not say the memory exists in the other scope. Both times it happened the
  model moved on without retrying.
- **`memory_edit` always rewrites the whole body** (all 80 edits sent a full
  `body`; one memory was rewritten 23 times in a session) — tracked separately
  as [memory-edit-append](memory-edit-append.md).
- `memory_search` was called 3 times in 190 calls, all to answer the owner,
  never before a write; `memory_delete` never. Ranking is single-substring with
  no cross-scope option.

## What it takes (the safe small fixes)

1. On `memory_write` of an existing file, keep the stored `type` when the
   argument is omitted (as `memory_edit` does), and say whether the call created
   or replaced the memory and the old type when it changed.
2. On a scope miss, check the other scope for the same slug and say where it
   exists (`it exists in global; pass scope: "global"`).
3. On write, run the same scoring `memory_search` uses over the new description
   and body and list any strong existing match in the result.
4. Point `templates/memory.md` and the nudge tail at `memory_edit` for updates
   and at `memory_search` before writing, not only `memory_write`.

Each is a result-text or prompt-wording change in
`crates/hrdr-tools/src/memory.rs` and
`crates/hrdr-agent/src/templates/memory.md`, with a test per behaviour.
