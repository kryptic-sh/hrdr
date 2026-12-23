# Memory recall excludes facts about other machines (proposal)

Raised 2026-12-23.

**Open:** a proposal, not the owner's: recall filters out facts about other
machines, because the global memory folder can be copied between them. No rule
excluding other machines' facts exists in the prompt today.

**What it takes:** an owner decision: implement a machine-provenance recall
filter (facts would need to carry their machine; copied global facts would be
hidden) or leave recall as it is. If accepted, a recall-side change and tests.

**Options:** implement a machine-provenance recall filter, or leave recall as it
is.

**Recommendation (not an answer):** leave recall as it is — the placement rule
already starts machine facts with the machine name, and a filter would drop
useful facts on a new machine.

**Evidence:** `docs/prompt.md#memory-placement`.
