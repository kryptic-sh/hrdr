# Group thinking and tool calls into transcript sections in TUI and hub PWA

Raised 2026-12-20 (decisions 2026-12-21).

**Open:** render one expandable activity section per run between actual chat
outputs: consecutive thinking blocks and tool calls belong in the same section
in original order, closed when the model emits normal assistant text; the next
thinking/tool run starts a new section. Collapsed summary aggregates thinking
time across every thought in the group and reports tool/file activity (e.g.
`Thought for {thinking_time}, read {reads} files, edited {writes} files, called {tool_calls}`);
expanded view renders all thoughts and tool calls. Apply to both TUI and hub PWA
through the shared Rust transcript core in
[transcript-core](../plan/transcript-core.md), not separate TUI/PWA logic.

Current state: TUI `group_absorbs` treats non-empty reasoning as a boundary, so
thought blocks and tool-only groups alternate; `edit`/`replace` are always-full
and excluded; reloaded hub views also need the timing metadata.

**Decided (owner, 2026-12-21; recorded in
`docs/transcript-core.md#decisions`):** `edit`/`replace` keep breaking a section
and render in full; the summary counts distinct paths for the built-in file
tools (a path extractor per tool) and calls for everything else; thinking time
comes from the per-record time every record will carry.

**Evidence:** `group_absorbs`/`tool_group_summary`
(`crates/hrdr-tui/src/ui/tool_group.rs`), `EntryKind::Reasoning { took_ms }`,
persisted `Record` carries no durations, hub wire sends
`ReasoningDelta`/`ToolStart`/`ToolOutput`/`ToolEnd` with no grouping/timing.
