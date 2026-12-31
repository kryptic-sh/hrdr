# Nurture slice 4 built-in skill parked for review

_2026-12-31_

**Parked branch:** `wip/nurture-slice4` (commit `6b9eeda` —
`feat(skills): embed built-in skills and add nurture playbook`, pushed).

Slice 4 of [the nurture plan](../plan/nurture.md) was written, passed its local
checks, and had its first review blockers and nits applied in `6b9eeda`. The
fresh re-review was cancelled when the slice was parked, so start a fresh review
when resuming. Nothing from slice 4 is on `main` yet.

## What is left

- Finish the slice 4 review, apply any blockers/nits, and land it on `main`.
- The review should check built-in skill extraction/fingerprint/owner-only
  modes, `REQUIRED_TOOLS` gating (including local-edit immunity and jailed /
  allow-listed profiles), the `nurture` skill and six reference playbooks,
  built-in name claims, docs updates and tests.
- Then continue nurture slice 5 (topic doc, docs links, e2e and plan retirement)
  from the plan.
