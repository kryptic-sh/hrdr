# The memory prompt asks for saving at the ends of a task, not as facts appear

2027-01-02, raised from a memory (`save-memory-before-the-pre-compaction-nudge`)
that had to work around a harness nudge.

**Open:** `crates/hrdr-agent/src/templates/memory.md` says when to save memory
("as soon as the user states or corrects something that will still hold next
session … and before you finish a task, for anything you had to find out by
failing or searching"), but in practice sessions deferred saving until the end
or until a compaction reminder, and the pre-compaction reminder itself arrived
too late (a bug since fixed in `988d079`). The habit of saving durable facts as
they appear — at slice boundaries, not only when finishing — is not stated as
its own line.

**What it would take:** tighten `memory.md`'s "When" bullet: save each durable
fact as a normal step the moment it is established or verified (a slice
boundary, a decision, a gotcha just hit), not only before finishing and not
waiting for a compaction reminder; a reminder is a last call, not the plan. Keep
the placement rules as they are.

**Evidence:** memory `save-memory-before-the-pre-compaction-nudge` (global);
`crates/hrdr-agent/src/templates/memory.md` first bullet.
