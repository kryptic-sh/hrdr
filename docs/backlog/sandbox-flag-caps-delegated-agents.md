# An explicit sandbox flag always wins

Raised 2026-12-23.

**Open:** for `--agent` profiles the more confined of the flag and the declared
mode wins, and a delegated profile's declared mode applies as it is.

**Decided (owner, 2026-12-26):** a sandbox flag always wins over a profile's
declared mode, for the main agent and for delegated ones, whether it is stricter
or looser. The built-in `prisoner` is the one exception and stays jailed.

**What it takes:** the jail of an untrusted directory is not a profile's choice
and stays as it is; `session_sandbox_after_profile` and the delegation path, a
test of every combination, `docs/sandbox.md` and the guides.

**Evidence:** `delegation/task_config.rs`, `docs/sandbox.md#jail`,
`effective_sandbox`.
