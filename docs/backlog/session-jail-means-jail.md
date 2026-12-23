# Session jail means jail

Raised 2026-12-21 (owner decision).

**Open:** under `--sandbox jail` the main agent gets the jail tool set, and a
jailed session starts only jailed sub-agents. Delete the write floor in
`effective_sandbox` and its notice (with its `prisoner` pointer); rewrite
`a_write_capable_session_cannot_be_jailed_and_is_told_why` and
`effective_sandbox_matches_the_decision_table` for the new table; refuse a
write-capable sub-agent under a jailed session.

**What it takes:** the sandbox decision table change, tests and docs
(`docs/sandbox.md#jail`).
