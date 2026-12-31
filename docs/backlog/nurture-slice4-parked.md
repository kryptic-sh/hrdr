# Nurture slice 4 built-in skill parked for review

_2026-12-31_

**Parked branch:** `wip/nurture-slice4` (commit `0caa2ee` —
`feat(skills): embed built-in skills and add nurture playbook`).

Slice 4 of [the nurture plan](../plan/nurture.md) was written and passed its
local checks, but its independent review had not finished when the session
wrapped up (the reviewer run was cancelled on wrap-up, so start a fresh review
on resume). Nothing from slice 4 is on `main` yet.

## What is left

- Finish the slice 4 review, apply any blockers/nits, and land it on `main`.
- The review should check built-in skill extraction/fingerprint/owner-only
  modes, `REQUIRED_TOOLS` gating (including local-edit immunity and jailed /
  allow-listed profiles), the `nurture` skill and six reference playbooks,
  built-in name claims, docs updates and tests.
- Then continue nurture slice 5 (topic doc, docs links, e2e and plan retirement)
  from the plan.
