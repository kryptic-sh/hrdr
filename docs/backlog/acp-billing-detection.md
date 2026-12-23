# Detect an ACP agent's billing when `billing` is unset, and label Command Code's cost

Raised 2026-12-21 (owner decision).

**Open:** config `billing` wins; otherwise read the agent's auth kind —
`_auth/status_update`'s `authStatus.kind`, or for Claude the `auth/status`
active account's `_meta.claudeCode.kind` — mapping `account` to `subscription`
and `api_key`, `external`, `gateway` to `metered`, re-applied on every update;
otherwise the preset default (`AcpBilling::default_for`). The ACP reader loop in
`acp/mod.rs` drops every notification but `session/update` and
`quota/status_update` today, so it needs the auth notification and the
`auth/status` call. `/usage` should say when billing was detected rather than
configured. No environment-variable or credential-file heuristic.

Also label Command Code's reported cost as a list-price estimate on `/usage`:
Command Code reports `estimateSessionCostUsd`, so its cost should read as a
list-price estimate rather than plain spend.

**What it takes:** auth-status reading, mapping, card wording and tests; wording
in `format_acp_cost_lines`/`usage_report.rs` and a test; detail in
`docs/usage.md#acp-cost-and-billing` and `#decisions-owner-2026-12-21`.

**Evidence:** `crates/hrdr-agent/src/acp/mod.rs`,
`crates/hrdr-agent/src/acp/protocol.rs`,
`crates/hrdr-agent/src/usage_report.rs`, `crates/hrdr-agent/src/oauth.rs`.
