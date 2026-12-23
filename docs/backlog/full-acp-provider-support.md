# Full ACP support for every ACP provider

Raised 2026-12-21 (owner, first after the release).

**Open:** complete ACP support for every ACP provider (not only Grok's
`grok-acp`): the editor/ACP surfaces and capabilities each provider exposes,
capability discovery, session modes/auth, plan and tool diffs, and the remaining
gaps against the shipped presets.

**What it takes:** scope a plan once the release gate clears; evaluate every
current and planned ACP provider. Grok's preset is its own item
([grok-xai-provider-and-grok-acp](grok-xai-provider-and-grok-acp.md)).

**Evidence:** ACP client/presets exist (`crates/hrdr-agent/src/acp/`), but this
post-release item has no plan or slices yet.
