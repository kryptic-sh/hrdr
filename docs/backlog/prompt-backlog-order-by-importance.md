# The prompt has no rule to order the backlog by importance when new work lands

2027-01-02, raised from the memory `prioritize-user-work-by-importance`.

**Open:** `crates/hrdr-agent/src/templates/base.md` tells an agent to record new
work in the project's backlog as soon as it is asked and to follow the project's
own layout, but says nothing about _where_ in an ordered backlog the new item
goes — a session appends it, and the queue stops reflecting importance. hrdr's
own `docs/backlog/README.md` states "items are ordered by importance, most
important first", but a project without that sentence gets an importance-ordered
list that only grows at the bottom.

**What it would take:** one sentence in the backlog part of `base.md` (or in
`todo.md` where user work is recorded): when adding work the user asked for,
assess its importance and place it in the backlog (and a plan's list) at the
right position, most important first, rather than appending it — and re-order
when importance changes.

**Evidence:** memory `prioritize-user-work-by-importance` (project);
`crates/hrdr-agent/src/templates/base.md:42-60`.
