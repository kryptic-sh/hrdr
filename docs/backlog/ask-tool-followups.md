# `ask` tool follow-ups

Raised 2026-12-14.

**Open:** build three decided calls. (1) `ask` counts as one tool round and one
`max_steps` step, and nothing discourages a second one in the same turn. (2)
`cap_to_jail_set` drops `ask`; that stays. (3) the fixed `"Chat about this"` row
is keyed `1..=9` beside the options without being returned as a numbered choice.

**Decided (owner, 2026-12-26):** the model is nudged after a second ask in one
turn; `ask` stays out of `jail`; the fixed "Chat about this" row is unnumbered
at every size.

**What it takes:** the nudge beside `RepeatGuard`, which already catches a third
identical call; the row's label and its key; a test for each.

**Evidence:** `crates/hrdr-tools/src/tools/ask.rs`,
`crates/hrdr-tools/src/registry.rs` (`JAIL_TOOLS`, `cap_to_jail_set`),
`turn_loop/repeat.rs`.
