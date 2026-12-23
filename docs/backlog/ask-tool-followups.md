# `ask` tool follow-ups

Raised 2026-12-14.

**Open:** three product calls: (1) repeated asks in one turn — `ask` counts as
one tool round and one `max_steps` step, and `RepeatGuard` already catches an
identical third call; decide whether to cap or nudge after a second ask in one
turn; (2) jailed main agent — `cap_to_jail_set` drops `ask`; decide whether a
jailed interactive session should keep it (`JAIL_TOOLS` would have to name it);
(3) the fixed `"Chat about this"` row is keyed `1..=9` alongside the options up
to nine without being returned as a numbered choice; decide whether it should be
unnumbered at every size.

**What it takes:** three small calls, one per option above.

**Options:** (1) nudge after a second ask, cap it, or leave it; (2) keep `ask`
out of jail for now, or add it to `JAIL_TOOLS`; (3) keep the fixed row keyed
`1..=9` but labelled unnumbered, or unnumber it at every size.

**Recommendation (not an answer):** nudge after a second ask, keep `ask` out of
jail for now, and keep the fixed row keyed `1..=9` but labelled unnumbered —
`RepeatGuard` already catches a third identical call, `cap_to_jail_set` drops
`ask`, and the row is not returned as a numbered choice.

**Evidence:** `crates/hrdr-tools/src/tools/ask.rs`,
`crates/hrdr-tools/src/registry.rs` (`JAIL_TOOLS`, `cap_to_jail_set`),
`turn_loop/repeat.rs`.
