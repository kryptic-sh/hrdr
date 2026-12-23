# Do the memory placement rules apply to hrdr's own agent sessions

Raised 2026-12-22.

**Open:** do the memory rules in `docs/prompt.md#memory-placement` apply to our
own agent sessions on hrdr too — that is, a "Lessons learned" section in
`AGENTS.md` for what holds on any machine? Working assumption: no change until
answered.

**What it takes:** an owner yes/no; if yes, add the section/rule and tests.

**Options:** apply the memory placement rules to hrdr's own agent sessions (add
a "Lessons learned" section in `AGENTS.md`), or leave `AGENTS.md` as it is.

**Recommendation (not an answer):** leave it unchanged until answered —
`AGENTS.md` carries no Lessons learned section and no code reads one.

**Evidence:** `docs/prompt.md#memory-placement`, `AGENTS.md` (no hrdr-specific
Lessons learned section).
