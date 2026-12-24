# Put the memory placement rules in hrdr's AGENTS.md

Raised 2026-12-22; decided 2026-12-23: yes, so that every agent working on hrdr
follows the same rules, whatever its memory tool is called.

**Open:** `AGENTS.md` doesn't say yet where a lesson goes. The rules: true for
this project on any machine, `AGENTS.md` or the doc that owns the topic; true
for this project on one machine, the agent's project memory; true for one
machine in any project, the agent's global memory.

**What it takes:** a section with those rules and a short "Lessons learned"
section, both outside the `org-rules` markers, with each lesson checked against
the tree first. Check that agy reads a project's `AGENTS.md`.

**Evidence:** `docs/prompt.md#memory-placement` has the rules for hrdr's own
users; `AGENTS.md` has neither section.
