# Should a sandbox flag cap delegated agent profiles

Raised 2026-12-23.

**Open:** `--agent` profiles are capped by `--sandbox X` (the more confined
wins), but outside a jailed session a delegated profile's declared mode applies
as it is, so one declaring `sandbox: none` runs unconfined under
`--sandbox write`. No built-in agent would change.

**What it takes:** one owner choice; no built-in agent would change.

**Options:** cap delegated profiles the same way (the more confined wins), or
leave a delegated profile's declared mode as it is outside a jailed session and
rely on the docs.

**Recommendation (not an answer):** cap them; no built-in agent would change.

**Evidence:** `delegation/task_config.rs`, `docs/sandbox.md#jail`,
`effective_sandbox`. Working assumption: no change until answered.
