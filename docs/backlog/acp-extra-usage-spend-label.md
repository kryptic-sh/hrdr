# `/usage` says "not counted as spend" for a plan that can bill extra usage

2027-01-02

**Open:** on subscription billing `/usage` labels an ACP agent's cost
"API-equivalent, not counted as spend" (`format_acp_cost_lines`). A Claude plan
with extra usage turned on can bill beyond its limits, so that can be wrong. It
affects an Enterprise login on the `claude-acp` preset, and any entry with
`billing = "subscription"`.

**What it takes:** check what `claude-agent-acp`'s `extra_usage` quota pool
reports while extra usage is being spent, and have `/usage` and `docs/usage.md`
say that such a turn may be billed.

**Evidence:** the pool is `EXTRA_USAGE` in the adapter's `dist/quota-status.js`
(0.120.1); what it sends in that state was not checked.
