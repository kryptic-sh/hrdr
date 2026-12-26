# Provider-named replay fields in session JSON

Raised 2026-12-20.

**Open:** `persisted_messages` writes `anthropic_thinking_blocks` and
`responses_reasoning_items`; fold into one tagged `provider_replay` enum, one
variant per dialect, so cross-provider replay stays impossible.
`AgentEvent::History(Arc<Vec<ChatMessage>>)` carries provider-shaped messages
through the event seam only to trigger a TUI save — move it to an agent→store
channel.

**What it takes:** [transcript-core](../plan/transcript-core.md) /
[agent-seam](../plan/agent-seam.md) slices and tests.
