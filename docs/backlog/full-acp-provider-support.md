# Full ACP support for every ACP provider

Raised 2026-12-21 (owner, first after the release).

**Open:** complete ACP support for every ACP provider (not only Grok's
`grok-acp`): the editor/ACP surfaces and capabilities each provider exposes,
capability discovery, session modes/auth, plan and tool diffs, and the remaining
gaps against the shipped presets.

**What it takes:** scope a plan once the release gate clears; evaluate every
current and planned ACP provider. Grok's preset landed 2027-01-02 (see
`docs/providers.md#grok-xai-support`).

**Limit:** session auth for `claude-acp` stays inside
[its policy](../providers.md#claude-acp-policy): hrdr does not advertise a
terminal login to the adapter or offer a Claude.ai login of its own.

**Evidence:** ACP client/presets exist (`crates/hrdr-agent/src/acp/`), but this
post-release item has no plan or slices yet.
