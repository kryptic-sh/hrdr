# Goal re-set cadence: avoid full-text re-sets to bump a counter

Raised 2026-12-20 (minor transcript-mining finding).

**Open:** a run re-`set` its goal 17 times just to bump a "slice N/10" counter
in its text (about 900 characters each). `GoalOp` (`tools/goal.rs`) is only
`Set`/`Pause`/`Resume`/`Clear`; `goal_set` replaces the whole text.

**What it takes:** a goal edit op or a cadence counter, low priority.
