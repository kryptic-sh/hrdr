# Provider-named replay fields in session JSON

Raised 2026-12-20.

**Open:** `persisted_messages` writes `anthropic_thinking_blocks` and
`responses_reasoning_items`; fold into one tagged `provider_replay` enum, one
variant per dialect, so cross-provider replay stays impossible.

**What it takes:** [transcript-core](../plan/transcript-core.md) /
[agent-seam](../plan/agent-seam.md) slices and tests.
